//! One native agent turn, end to end (`ctl-native-agent-turn-run`, `docs/architecture.md`, "The native agent
//! sandbox"). [`run_turn`] is what workctl runs when the operator switch selects fastenv and the provider is ready.
//! Rules this file keeps:
//!
//! - **Refused by name before any side effect.** The request is built and accepted ([`build_request`]), the
//!   worktree is validated and listed (`plan_worktree_copy`), and the login is checked, all before one volume
//!   exists. Nothing falls back to Docker or to the host.
//! - **The job sees two volumes.** The isolated worktree copy at `/workspace` and the private login home. The
//!   vendor login is put into the login home only, as the one file the server admits there, from bytes the caller
//!   holds. The prompt is put into the worktree copy as a file because a job has no stdin. It is read by the job's
//!   `sh` and never appears in an argv.
//! - **Edits come back by value.** After the job exits and its subtree is shown gone, the worktree copy is read
//!   back through `agent_volume_read`. Every path is validated again here (no `.git`, no secret, no escape, no
//!   symlink on the way). A file the agent changed is written to the real worktree only when the host file still
//!   is what the copy started from. A host edit made during the turn is `worktree-changed-during-turn` and nothing
//!   is written. Deletions the agent made are applied to regular files. A cancelled, killed or expired turn
//!   writes nothing back.
//! - **Cleanup on every path.** Both volumes are removed for a completed, failed, cancelled or refused turn. The
//!   job is removed and its descendant inventory must be empty (`run_native_agent_turn`). A journal record names the
//!   turn's job and volumes while it lives, so [`reap_dead_turns`] stops and removes what a dead controller left.
//!   A live controller's turn is never touched, because the record names the pid and its start time.
//!
//! Not claimed: file modes (a copied file loses its executable bit, an existing file keeps its host mode), commits
//! (the copy has no `.git`, so the agent edits files and the edits come back uncommitted), a separate stderr (the
//! job's output is one stream), and a live claude login with a model call through the relay. That run is the owner's
//! supervised step.

use crate::native_agent::{
    build_request, run_native_agent_turn, AgentJobSpec, AgentRefusal, Cleanup, NativeAgentHost,
    NativeAgentOutcome, VENDOR_ENDPOINT,
};
use crate::native_agent_volume_wire::{ReadEntry, LOGIN_FILE_PATH};
use crate::native_agent_volumes::{
    login_volume_name, plan_worktree_copy, prepare_turn_volumes, secret_component,
    worktree_volume_name, EntryKind, TreeManifest, TurnEnd, TurnVolumeRequest, VolumeProvider,
    VolumeRefusal,
};
use crate::native_ci::{
    EvidenceTier, HostObservation, HostPhase, NativeApproval, NativeCiOutcome, RunEnv,
};
use crate::STABLE_WORKDIR;
use ring::digest;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// The first argument of workctl's native turn wrapper (`workctl native-agent-turn ...`). `forge-agent` reads it to
/// stop the wrapper with SIGTERM, not SIGKILL, so the wrapper can stop its job and remove its volumes.
pub const NATIVE_TURN_SUBCOMMAND: &str = "native-agent-turn";
/// The wrapper's exit code when it could not show its job and volumes removed (`EX_TEMPFAIL`).
pub const EXIT_CLEANUP_UNCONFIRMED: i32 = 75;
/// The wrapper's exit code for a turn cancelled and shown cleaned up (128 + SIGINT, the shell's convention).
pub const EXIT_CANCELLED: i32 = 130;
/// The wrapper's exit code for a refusal by name (`EX_CONFIG`).
pub const EXIT_REFUSED: i32 = 78;
/// The wrapper's exit code for a turn that started and is not a reply (`EX_SOFTWARE`).
pub const EXIT_NOT_A_REPLY: i32 = 70;

/// The prompt file in the worktree copy. It is never written back.
pub const PROMPT_FILE: &str = ".ctl-agent-prompt";
/// The most changed bytes a turn writes back.
pub const WRITEBACK_MAX_BYTES: u64 = 256 << 20;

/// The provider as a whole turn needs it: the job, the volumes, and the login and read-back calls.
pub trait TurnProvider: NativeAgentHost + VolumeProvider {
    /// Put the vendor login into the login home. The bytes are a secret and no error may carry them.
    fn deliver_login(&self, volume: &str, login: &[u8]) -> Result<(), VolumeRefusal>;
    /// Put one file into a volume.
    fn put_bytes(&self, volume: &str, path: &str, bytes: &[u8]) -> Result<(), VolumeRefusal>;
    /// The worktree copy as a file tree, every page.
    fn read_tree(&self, volume: &str) -> Result<Vec<ReadEntry>, VolumeRefusal>;
    /// One file of the copy, checked against its listing.
    fn read_file(&self, volume: &str, entry: &ReadEntry) -> Result<Vec<u8>, VolumeRefusal>;
}

impl<T: crate::native_wire::WireIo> TurnProvider for crate::native_wire::WireHost<T> {
    fn deliver_login(&self, volume: &str, login: &[u8]) -> Result<(), VolumeRefusal> {
        crate::native_wire::WireHost::deliver_login_file(self, volume, login)
    }
    fn put_bytes(&self, volume: &str, path: &str, bytes: &[u8]) -> Result<(), VolumeRefusal> {
        crate::native_wire::WireHost::put_bytes_file(self, volume, path, bytes)
    }
    fn read_tree(&self, volume: &str) -> Result<Vec<ReadEntry>, VolumeRefusal> {
        crate::native_wire::WireHost::read_tree(self, volume)
    }
    fn read_file(&self, volume: &str, entry: &ReadEntry) -> Result<Vec<u8>, VolumeRefusal> {
        crate::native_wire::WireHost::read_file(self, volume, entry)
    }
}

/// The vendor login, held for delivery. It is never printed: `Debug` shows only its length.
pub struct LoginBytes(pub Vec<u8>);

impl std::fmt::Debug for LoginBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LoginBytes({} bytes)", self.0.len())
    }
}

/// Everything one turn is made of, beyond the agent job spec.
pub struct TurnSpec<'a> {
    /// The job spec. `worktree_volume`, `login_volume` and the command are set by [`run_turn`].
    pub job: AgentJobSpec<'a>,
    /// Names this turn's volumes. Letters, digits, `-` and `_`.
    pub turn_id: &'a str,
    /// The directory every approved worktree lives under.
    pub worktrees_root: &'a Path,
    /// The prompt the vendor reads on stdin. `None` gives it an empty stdin.
    pub prompt: Option<&'a [u8]>,
    /// The vendor login the delivery step puts in the login home.
    pub login: &'a LoginBytes,
    /// Where the journal records the turn while it lives. `None` keeps no record.
    pub journal: Option<&'a Path>,
}

/// How a turn that started did not become a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotReply {
    /// Cancelled and shown gone.
    Cancelled,
    /// The wall clock passed.
    DeadlineExceeded,
    /// Ended by a signal, interrupted, or nobody can say what became of it.
    Unreliable,
    /// The job ended but the edits could not come back, or the subtree is not shown gone.
    Unconfirmed,
}

/// What a turn is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    /// Refused before a side effect, or a step failed and everything made was removed.
    Refused(AgentRefusal),
    /// The vendor exited and its subtree is gone. `exit_code` is the vendor's. `stdout` is the job's one stream.
    Reply {
        exit_code: i32,
        stdout: Vec<u8>,
        tier: EvidenceTier,
        written: Vec<String>,
        deleted: Vec<String>,
    },
    /// Started and did not become a reply. Nothing was written back.
    NotReply {
        why: NotReply,
        detail: String,
        /// True only when the job was removed, its inventory was empty and both volumes were removed.
        cleanup_confirmed: bool,
    },
}

fn refuse(name: &'static str, detail: impl Into<String>) -> AgentRefusal {
    AgentRefusal {
        name,
        detail: detail.into(),
    }
}

fn of_volume(r: VolumeRefusal) -> AgentRefusal {
    AgentRefusal {
        name: r.name,
        detail: r.detail,
    }
}

/// The job's argv: `sh` enters the worktree copy, points stdin at the prompt file (or nothing) and execs the
/// vendor. No prompt text is in an argv.
pub fn wrap_command(vendor_argv: &[String], with_prompt: bool) -> Vec<String> {
    let stdin = if with_prompt {
        format!("{STABLE_WORKDIR}/{PROMPT_FILE}")
    } else {
        "/dev/null".to_string()
    };
    let mut out = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("cd {STABLE_WORKDIR} && exec \"$@\" < {stdin}"),
        "ctl-agent-turn".to_string(),
    ];
    out.extend(vendor_argv.iter().cloned());
    out
}

/// Split `repository@sha256:<64 hex>`. An image that is not pinned by digest is refused.
pub fn split_pinned_image(image: &str) -> Result<(String, String), AgentRefusal> {
    let Some((repo, digest)) = image.split_once('@') else {
        return Err(refuse(
            "image-not-pinned",
            "the native agent image must be named `repository@sha256:<64 hex>`; a tag is not a pin",
        ));
    };
    let hexed = digest
        .strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    if repo.is_empty() || !hexed {
        return Err(refuse(
            "image-not-pinned",
            "the native agent image must be named `repository@sha256:<64 hex>`",
        ));
    }
    Ok((repo.to_string(), digest.to_string()))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(crate::native_ci::hex(ctx.finish().as_ref()))
}

/// The sha256 of every regular file the copy starts from, by relative path.
fn base_hashes(manifest: &TreeManifest) -> Result<BTreeMap<PathBuf, String>, AgentRefusal> {
    let mut out = BTreeMap::new();
    for e in &manifest.entries {
        if let EntryKind::File { .. } = e.kind {
            let h = sha256_file(&manifest.root.join(&e.rel)).map_err(|err| {
                refuse("worktree-unreadable", format!("{}: {err}", e.rel.display()))
            })?;
            out.insert(e.rel.clone(), h);
        }
    }
    Ok(out)
}

/// A path read back from the copy, validated again here. The server refuses most of these too. This is the check
/// that stands between a hostile or buggy provider and the real worktree.
fn checked_rel(path: &str) -> Result<PathBuf, AgentRefusal> {
    let bad = |why: &str| {
        refuse(
            "write-back-path-refused",
            format!("{path:?} read back from the copy {why}"),
        )
    };
    if path.is_empty() || path.contains('\0') || path.len() > 4096 {
        return Err(bad("is empty, has a NUL or is too long"));
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(bad("is absolute"));
    }
    for c in p.components() {
        match c {
            Component::Normal(s) => {
                if s == ".git" {
                    return Err(bad("names .git"));
                }
            }
            _ => return Err(bad("has a component that is not a plain name")),
        }
    }
    if let Some(s) = secret_component(p) {
        return Err(refuse(
            "secret-path",
            format!("{path:?} read back from the copy names a secret `{s}`; it is never written to the worktree"),
        ));
    }
    Ok(p.to_path_buf())
}

/// No component of `rel` under `root` may be a symlink, so a write cannot leave the worktree.
fn no_symlink_on_way(root: &Path, rel: &Path) -> Result<(), AgentRefusal> {
    let mut cur = root.to_path_buf();
    for c in rel.components() {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(refuse(
                    "write-back-path-refused",
                    format!(
                        "{} is a symlink on the way into the worktree",
                        cur.display()
                    ),
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(refuse(
                    "worktree-unreadable",
                    format!("{}: {e}", cur.display()),
                ))
            }
        }
    }
    Ok(())
}

struct Plan {
    dirs: Vec<PathBuf>,
    /// (relative path, bytes, mode for a new file)
    files: Vec<(PathBuf, Vec<u8>, u32)>,
    deletes: Vec<PathBuf>,
}

/// Read the copy back and decide what changes. Nothing in the worktree is touched here.
fn plan_write_back(
    host: &dyn TurnProvider,
    volume: &str,
    manifest: &TreeManifest,
    base: &BTreeMap<PathBuf, String>,
) -> Result<Plan, AgentRefusal> {
    let root = &manifest.root;
    let entries = host.read_tree(volume).map_err(of_volume)?;
    let mut plan = Plan {
        dirs: Vec::new(),
        files: Vec::new(),
        deletes: Vec::new(),
    };
    let mut seen_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut changed_bytes = 0u64;
    for e in &entries {
        // The prompt file is ours, put there for the job's stdin. It never goes back, whatever the job did to it.
        if e.path == PROMPT_FILE {
            continue;
        }
        let rel = checked_rel(&e.path)?;
        no_symlink_on_way(root, &rel)?;
        let dest = root.join(&rel);
        match e.kind.as_str() {
            "dir" => match fs::symlink_metadata(&dest) {
                Ok(m) if !m.is_dir() => {
                    return Err(refuse(
                        "write-back-path-refused",
                        format!(
                            "{} is a directory in the copy and not on the host",
                            rel.display()
                        ),
                    ))
                }
                Ok(_) => {}
                Err(_) => plan.dirs.push(rel),
            },
            "file" => {
                seen_files.insert(rel.clone());
                let current = match fs::symlink_metadata(&dest) {
                    Ok(m) if m.is_file() => Some(sha256_file(&dest).map_err(|err| {
                        refuse("worktree-unreadable", format!("{}: {err}", rel.display()))
                    })?),
                    Ok(_) => {
                        return Err(refuse(
                            "write-back-path-refused",
                            format!(
                                "{} is a file in the copy and not on the host",
                                rel.display()
                            ),
                        ))
                    }
                    Err(_) => None,
                };
                let started = base.get(&rel);
                if current.as_deref() == Some(e.sha256.as_str()) {
                    continue;
                }
                // The host file moved while the turn ran: neither side's edit is dropped silently.
                if let (Some(started), Some(now)) = (started, current.as_ref()) {
                    if started != now && *started != e.sha256 {
                        return Err(refuse(
                            "worktree-changed-during-turn",
                            format!("{} changed on the host while the turn ran", rel.display()),
                        ));
                    }
                    if started != now {
                        // The agent did not touch it. The host edit stays.
                        continue;
                    }
                }
                if started.is_none() && current.is_some() {
                    return Err(refuse(
                        "worktree-changed-during-turn",
                        format!("{} appeared on the host while the turn ran", rel.display()),
                    ));
                }
                changed_bytes = changed_bytes.saturating_add(e.size);
                if changed_bytes > WRITEBACK_MAX_BYTES {
                    return Err(refuse(
                        "write-back-too-large",
                        format!("the changed files pass {WRITEBACK_MAX_BYTES} bytes"),
                    ));
                }
                let bytes = host.read_file(volume, e).map_err(of_volume)?;
                let mode = u32::from_str_radix(e.mode.trim_start_matches("0o"), 8).unwrap_or(0o644)
                    & 0o755;
                plan.files.push((rel, bytes, mode | 0o600));
            }
            other => {
                return Err(refuse(
                    "write-back-path-refused",
                    format!("{:?} has kind {other:?}", e.path),
                ))
            }
        }
    }
    // A file the copy started with and the agent deleted.
    for rel in base.keys() {
        if seen_files.contains(rel) {
            continue;
        }
        no_symlink_on_way(root, rel)?;
        let dest = root.join(rel);
        if let Ok(m) = fs::symlink_metadata(&dest) {
            if !m.is_file() {
                continue;
            }
            let now = sha256_file(&dest).map_err(|err| {
                refuse("worktree-unreadable", format!("{}: {err}", rel.display()))
            })?;
            if base.get(rel) != Some(&now) {
                return Err(refuse(
                    "worktree-changed-during-turn",
                    format!("{} changed on the host while the turn ran", rel.display()),
                ));
            }
            plan.deletes.push(rel.clone());
        }
    }
    Ok(plan)
}

fn apply_plan(root: &Path, plan: &Plan) -> Result<(Vec<String>, Vec<String>), AgentRefusal> {
    let io =
        |p: &Path, e: std::io::Error| refuse("write-back-failed", format!("{}: {e}", p.display()));
    for d in &plan.dirs {
        fs::create_dir_all(root.join(d)).map_err(|e| io(&root.join(d), e))?;
    }
    let mut written = Vec::new();
    for (rel, bytes, mode) in &plan.files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
        }
        let keep = fs::metadata(&dest)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777);
        let tmp = dest.with_extension(format!("ctl-turn-{}", std::process::id()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| io(&tmp, e))?;
        f.write_all(bytes).map_err(|e| io(&tmp, e))?;
        f.sync_all().map_err(|e| io(&tmp, e))?;
        drop(f);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(keep.unwrap_or(*mode)))
            .map_err(|e| io(&tmp, e))?;
        fs::rename(&tmp, &dest).map_err(|e| io(&dest, e))?;
        written.push(rel.display().to_string());
    }
    let mut deleted = Vec::new();
    for rel in &plan.deletes {
        let dest = root.join(rel);
        fs::remove_file(&dest).map_err(|e| io(&dest, e))?;
        deleted.push(rel.display().to_string());
    }
    Ok((written, deleted))
}

// ---- journal ---------------------------------------------------------------

/// What the journal records of a live turn. No secret, no path to one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRecord {
    pub turn_id: String,
    pub job_id: String,
    pub worktree_volume: String,
    pub login_volume: String,
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`, so a reused pid is not mistaken for the controller.
    pub start_ticks: u64,
}

impl TurnRecord {
    fn to_json(&self) -> String {
        serde_json::json!({
            "turn_id": self.turn_id, "job_id": self.job_id,
            "worktree_volume": self.worktree_volume, "login_volume": self.login_volume,
            "pid": self.pid, "start_ticks": self.start_ticks,
        })
        .to_string()
    }

    fn parse(text: &str) -> Option<TurnRecord> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let s = |k: &str| v.get(k)?.as_str().map(str::to_string);
        Some(TurnRecord {
            turn_id: s("turn_id")?,
            job_id: s("job_id")?,
            worktree_volume: s("worktree_volume")?,
            login_volume: s("login_volume")?,
            pid: u32::try_from(v.get("pid")?.as_u64()?).ok()?,
            start_ticks: v.get("start_ticks")?.as_u64()?,
        })
    }
}

/// Field 22 (start time in ticks) of a process's stat, or `None` when the process is gone or unreadable.
pub fn proc_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces, so count from the last `)`.
    let rest = stat.rsplit_once(')')?.1;
    let state = rest.split_whitespace().next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn record_path(dir: &Path, turn_id: &str) -> PathBuf {
    dir.join(format!("{turn_id}.json"))
}

fn write_record(dir: &Path, r: &TurnRecord) -> Result<(), AgentRefusal> {
    fs::create_dir_all(dir)
        .and_then(|()| fs::write(record_path(dir, &r.turn_id), r.to_json()))
        .map_err(|e| refuse("turn-journal-unwritable", format!("{}: {e}", dir.display())))
}

/// Stop and remove what a dead controller's turns left. A turn whose controller still lives is left alone. A
/// record stays when anything about its job or volumes could not be confirmed gone. Returns the turn ids cleaned.
pub fn reap_dead_turns(
    host: &dyn TurnProvider,
    dir: &Path,
    pause: &dyn Fn(),
) -> Result<Vec<String>, String> {
    let Ok(read) = fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut cleaned = Vec::new();
    let mut failures = Vec::new();
    for e in read.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(rec) = fs::read_to_string(&path)
            .ok()
            .and_then(|t| TurnRecord::parse(&t))
        else {
            failures.push(format!("{}: unreadable record", path.display()));
            continue;
        };
        if proc_start_ticks(rec.pid) == Some(rec.start_ticks) {
            continue;
        }
        match reap_one(host, &rec, pause) {
            Ok(()) => {
                let _ = fs::remove_file(&path);
                cleaned.push(rec.turn_id);
            }
            Err(why) => failures.push(format!("turn {}: {why}", rec.turn_id)),
        }
    }
    if failures.is_empty() {
        Ok(cleaned)
    } else {
        Err(failures.join("; "))
    }
}

fn reap_one(host: &dyn TurnProvider, rec: &TurnRecord, pause: &dyn Fn()) -> Result<(), String> {
    let seen: HostObservation = host
        .observe(&rec.job_id)
        .map_err(|e| format!("the job could not be observed: {e:?}"))?;
    if matches!(
        seen.phase,
        HostPhase::Starting | HostPhase::Running | HostPhase::Stopping | HostPhase::Uncertain
    ) {
        let inc = seen
            .incarnation
            .clone()
            .ok_or("the live job names no incarnation to stop")?;
        host.stop(&rec.job_id, &inc, crate::native_ci::STOP_GRACE_SECS)
            .map_err(|e| format!("stop failed: {e:?}"))?;
        let mut ended = false;
        for _ in 0..100 {
            match host.observe(&rec.job_id) {
                Ok(o)
                    if matches!(
                        o.phase,
                        HostPhase::Exited
                            | HostPhase::Failed
                            | HostPhase::Removed
                            | HostPhase::Absent
                    ) =>
                {
                    ended = true;
                    break;
                }
                _ => pause(),
            }
        }
        if !ended {
            return Err("the job did not show ended after a stop".into());
        }
    }
    host.remove(&rec.job_id)
        .map_err(|e| format!("remove failed: {e:?}"))?;
    let left = host
        .descendants(&rec.job_id)
        .map_err(|e| format!("the descendant inventory failed: {e:?}"))?;
    if !left.is_empty() {
        return Err(format!("processes {left:?} survived the removal"));
    }
    for v in [&rec.worktree_volume, &rec.login_volume] {
        host.remove_volume(v).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---- the turn ----------------------------------------------------------------

/// Run one native agent turn. See the module comment for the rules.
pub fn run_turn(host: &dyn TurnProvider, t: &TurnSpec<'_>, env: &RunEnv<'_>) -> TurnOutcome {
    match run_turn_inner(host, t, env) {
        Ok(o) => o,
        Err(r) => TurnOutcome::Refused(r),
    }
}

fn run_turn_inner(
    host: &dyn TurnProvider,
    t: &TurnSpec<'_>,
    env: &RunEnv<'_>,
) -> Result<TurnOutcome, AgentRefusal> {
    // 1. Everything that can be refused is refused before one volume exists.
    let mut spec = t.job.clone();
    spec.worktree_volume = worktree_volume_name(t.turn_id);
    spec.login_volume = login_volume_name(t.turn_id);
    spec.vendor_argv = wrap_command(&t.job.vendor_argv, t.prompt.is_some());
    let request = build_request(&spec)?;
    let profile = t.job.profile.ok_or_else(|| {
        refuse(
            "vendor-has-no-login-profile",
            "the vendor declares no login profile",
        )
    })?;
    // A keyless profile (no credential file) has no login to deliver: opencode and codex against a keyless model
    // service. Any other profile keeps the one admitted login file.
    let keyless = profile.credential_paths.is_empty();
    if !keyless && profile.credential_paths != [LOGIN_FILE_PATH.to_string()] {
        return Err(refuse(
            "login-path-not-served",
            format!(
                "{} keeps its login at {:?}, and the native login home admits only {LOGIN_FILE_PATH}",
                profile.vendor, profile.credential_paths
            ),
        ));
    }
    if keyless && !t.login.0.is_empty() {
        return Err(refuse(
            "login-path-not-served",
            format!(
                "{} needs no login, and a login was handed to its turn",
                profile.vendor
            ),
        ));
    }
    if !keyless && t.login.0.is_empty() {
        return Err(refuse(
            "login-missing",
            "the vendor login to deliver is empty; sign in with the vendor CLI on the host",
        ));
    }
    let vreq = TurnVolumeRequest {
        turn_id: t.turn_id,
        worktrees_root: t.worktrees_root,
        worktree: t.job.worktree,
        max_bytes: crate::native_agent_volumes::WORKTREE_VOLUME_BYTES,
    };
    let manifest = plan_worktree_copy(&vreq).map_err(of_volume)?;
    let base = base_hashes(&manifest)?;

    // 2. The record, then the volumes. A crash from here on leaves a record the reaper reads.
    let job_id = request.job.job_id();
    if let Some(dir) = t.journal {
        let pid = std::process::id();
        write_record(
            dir,
            &TurnRecord {
                turn_id: t.turn_id.to_string(),
                job_id: job_id.clone(),
                worktree_volume: spec.worktree_volume.clone(),
                login_volume: spec.login_volume.clone(),
                pid,
                start_ticks: proc_start_ticks(pid).unwrap_or(0),
            },
        )?;
    }
    let drop_record = |confirmed: bool| {
        if confirmed {
            if let Some(dir) = t.journal {
                let _ = fs::remove_file(record_path(dir, t.turn_id));
            }
        }
    };
    let vols = match prepare_turn_volumes(host, &vreq) {
        Ok(v) => v,
        Err(e) => {
            drop_record(true);
            return Err(of_volume(e));
        }
    };
    if vols.worktree_volume != spec.worktree_volume || vols.login_volume != spec.login_volume {
        let _ = vols.finish(TurnEnd::Failed);
        drop_record(true);
        return Err(refuse(
            "worktree-not-isolated",
            "the volumes made are not the volumes the request names",
        ));
    }
    // The login goes in as bytes the caller holds. Nothing here reads a host file or logs the bytes.
    if !keyless {
        if let Err(e) = host.deliver_login(&vols.login_volume, &t.login.0) {
            let removed = vols.finish(TurnEnd::Failed).is_ok();
            drop_record(removed);
            return Err(of_volume(e));
        }
    }
    if let Some(prompt) = t.prompt {
        if let Err(e) = host.put_bytes(&vols.worktree_volume, PROMPT_FILE, prompt) {
            let removed = vols.finish(TurnEnd::Failed).is_ok();
            drop_record(removed);
            return Err(of_volume(e));
        }
    }

    // 3. The job.
    let approval = NativeApproval {
        mounts: request.job.mounts.clone(),
        endpoints: vec![VENDOR_ENDPOINT.to_string()],
        provider_key: None,
    };
    let outcome = run_native_agent_turn(host, &request, &approval, env);
    let (job, stdout, cleanup) = match outcome {
        NativeAgentOutcome::Refused(r) => {
            // Refused before the job started, so only the two volumes exist.
            let removed = vols.finish(TurnEnd::Failed).is_ok();
            drop_record(removed);
            return Err(r);
        }
        NativeAgentOutcome::Finished {
            job,
            stdout,
            cleanup,
        } => (job, stdout, cleanup),
    };
    let cleanup_clean = matches!(cleanup, Cleanup::Clean | Cleanup::NotStarted);

    // 4. What the turn became, and the edits when it is a reply.
    let end = match &job {
        NativeCiOutcome::Cancelled { .. } => TurnEnd::Cancelled,
        NativeCiOutcome::Passed(_) => TurnEnd::Completed,
        _ => TurnEnd::Failed,
    };
    let exit = match &job {
        NativeCiOutcome::Passed(e) => Some((e.exit_code, e.tier)),
        NativeCiOutcome::Failed { code, evidence } => Some((*code, evidence.tier)),
        _ => None,
    };
    let mut result: Result<TurnOutcome, AgentRefusal> = Ok(not_reply(&job, &cleanup));
    if let (Some((code, tier)), Some(out), true) = (exit, stdout, cleanup_clean) {
        // The subtree is gone and the exit is bound, so the copy is no longer written to.
        result = match plan_write_back(host, &vols.worktree_volume, &manifest, &base)
            .and_then(|plan| apply_plan(&manifest.root, &plan))
        {
            Ok((written, deleted)) => Ok(TurnOutcome::Reply {
                exit_code: code,
                stdout: out,
                tier,
                written,
                deleted,
            }),
            Err(r) => Ok(TurnOutcome::NotReply {
                why: NotReply::Unconfirmed,
                detail: format!("the edits did not come back ({}): {}", r.name, r.detail),
                cleanup_confirmed: false,
            }),
        };
    }

    // 5. Both volumes go on every path. The record stays unless the job and the volumes are shown gone.
    let volumes_removed = vols.finish(end).is_ok();
    let confirmed = cleanup_clean && volumes_removed;
    drop_record(confirmed);
    result.map(|o| match o {
        TurnOutcome::NotReply { why, detail, .. } => TurnOutcome::NotReply {
            why,
            detail,
            cleanup_confirmed: confirmed,
        },
        other => other,
    })
}

fn not_reply(job: &NativeCiOutcome, cleanup: &Cleanup) -> TurnOutcome {
    let (why, mut detail) = match job {
        NativeCiOutcome::Cancelled { stopped, .. } => (
            NotReply::Cancelled,
            format!("the turn was cancelled (stop confirmed: {stopped})"),
        ),
        NativeCiOutcome::DeadlineExceeded { stopped } => (
            NotReply::DeadlineExceeded,
            format!("the wall clock passed (stop confirmed: {stopped})"),
        ),
        NativeCiOutcome::Killed { signal } => (
            NotReply::Unreliable,
            format!("the job was ended by signal {signal}"),
        ),
        NativeCiOutcome::Interrupted(m) | NativeCiOutcome::Unknown(m) => {
            (NotReply::Unreliable, m.clone())
        }
        NativeCiOutcome::Passed(_) | NativeCiOutcome::Failed { .. } => (
            NotReply::Unconfirmed,
            "the job exited but its output or its empty subtree was not shown".to_string(),
        ),
        NativeCiOutcome::Refused { field, reason } => {
            (NotReply::Unreliable, format!("{field}: {reason}"))
        }
    };
    match cleanup {
        Cleanup::Clean | Cleanup::NotStarted => {}
        Cleanup::Survivors(p) => {
            detail.push_str(&format!("; processes {p:?} survived the removal"))
        }
        Cleanup::Unconfirmed(m) => detail.push_str(&format!("; cleanup is not confirmed: {m}")),
    }
    let unconfirmed = matches!(cleanup, Cleanup::Survivors(_) | Cleanup::Unconfirmed(_));
    TurnOutcome::NotReply {
        why: if unconfirmed {
            NotReply::Unconfirmed
        } else {
            why
        },
        detail,
        cleanup_confirmed: false,
    }
}

#[cfg(test)]
#[path = "native_agent_turn_tests.rs"]
mod native_agent_turn_tests;
