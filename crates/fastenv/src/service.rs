// service.rs — the service seam Platform calls: fork, exec, diff, and du over
// a unix socket.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md (the wire protocol)
//   - crates/fastenv/docs/redesign-architecture.md sections 4 and 5
//
// One request per line, one reply per line, both JSON. The caller links no
// fastenv crate: it needs the socket path and the protocol document.
//
// Every task has four limits it cannot omit: memory, CPU time, wall clock,
// and disk. A request without one is refused by name. A task that passes a
// limit is killed with its whole cgroup, and the reply says which limit.
//
// A task starts from a supported agent CLI image. The operator lists them in
// `<root>/service/agent-images.json` as `{"<cli>": "<image>@sha256:<digest>"}`,
// and the image must already be in fastenv's local store under the key
// `sha256-<hex>` (redesign-architecture section 5). The service never pulls and never resolves a tag.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::{self, ExecOptions};
use crate::grant::Refusal;
use crate::registry::{Registry, RegistryError};
use crate::{diff, du, fork};

/// Where the node registry listens when flowd hosts one (section 5).
const NODE_REGISTRY: &str = "127.0.0.1:5005";

/// The limits every task carries.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct TaskLimits {
    pub memory_bytes: Option<u64>,
    pub cpu_seconds: Option<u64>,
    pub wall_clock_secs: Option<u64>,
    pub disk_bytes: Option<u64>,
    /// Optional throttle, in CPUs. Not a stop limit.
    #[serde(default)]
    pub cpus: Option<f64>,
    #[serde(default)]
    pub pids: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Start a task workspace from a supported agent CLI image.
    Fork {
        cli: String,
        name: String,
        #[serde(default)]
        quota_bytes: Option<u64>,
    },
    Exec {
        fork: String,
        command: Vec<String>,
        limits: TaskLimits,
    },
    Diff {
        fork: String,
    },
    Du {
        fork: String,
    },
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    /// `bad_request`, `refused`, `not_found`, or `failed`.
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Response {
    Ok { ok: bool, result: Value },
    Err { ok: bool, error: ErrorBody },
}

fn ok(result: Value) -> Response {
    Response::Ok { ok: true, result }
}

fn err(kind: &str, message: impl Into<String>) -> Response {
    Response::Err {
        ok: false,
        error: ErrorBody {
            kind: kind.to_owned(),
            message: message.into(),
        },
    }
}

/// A fork name becomes a directory name, so it is a plain word.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The task's workspace: bound read-write at `/workspace`, the job's cwd. The
/// root of a job is read-only, so this is where its artifacts land.
fn workspace_dir(root: &Path, fork_id: &str) -> PathBuf {
    root.join("forks").join(fork_id).join("workspace")
}

/// Every file and directory under `dir` as an added change under `prefix`.
fn workspace_changes(dir: &Path, prefix: &str, out: &mut Vec<diff::DiffEntry>) -> Result<()> {
    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(it) => it.collect::<std::io::Result<_>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = format!("{prefix}/{}", e.file_name().to_string_lossy());
        out.push(diff::DiffEntry {
            path: path.clone(),
            change_type: diff::ChangeType::Added,
        });
        if e.file_type()?.is_dir() {
            workspace_changes(&e.path(), &path, out)?;
        }
    }
    Ok(())
}

/// The supported agent CLI images the operator listed.
pub fn load_catalog(root: &Path) -> Result<BTreeMap<String, String>> {
    let path = root.join("service").join("agent-images.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not a JSON object of cli to image", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// An image reference is by digest only: `<repo>@sha256:<64 hex>`. Returns
/// the store key of its content, `sha256-<hex>`. The key has no `:`, which an
/// overlayfs lower path cannot carry.
pub fn store_key(image: &str) -> Option<String> {
    let (repo, hex) = image.split_once("@sha256:")?;
    let ok = !repo.is_empty() && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit());
    ok.then(|| format!("sha256-{}", hex.to_ascii_lowercase()))
}

fn do_fork(root: &Path, cli: &str, name: &str, quota_bytes: Option<u64>) -> Response {
    if !valid_name(name) {
        return err("bad_request", "name must be 1 to 64 of [A-Za-z0-9_-]");
    }
    let catalog = match load_catalog(root) {
        Ok(c) => c,
        Err(e) => return err("failed", format!("{e:#}")),
    };
    let Some(image) = catalog.get(cli) else {
        let known: Vec<&str> = catalog.keys().map(String::as_str).collect();
        return err(
            "refused",
            format!("agent CLI '{cli}' is not supported; supported: {known:?}"),
        );
    };
    let Some(key) = store_key(image) else {
        return err(
            "failed",
            format!("the image listed for '{cli}' is not pinned by digest: {image}"),
        );
    };
    let registry = match Registry::open(root) {
        Ok(r) => r,
        Err(e) => return err("failed", format!("{e:#}")),
    };
    match registry.get_base(&key) {
        Ok(_) => {}
        Err(RegistryError::NotFound(_)) => {
            return err(
                "refused",
                format!(
                    "image {image} is not in the local store, and fastenv does not pull it \
                     (the node registry at {NODE_REGISTRY} is hosted by flowd only when its \
                     node config has an oci_registry: section)"
                ),
            )
        }
        Err(e) => return err("failed", format!("{e:#}")),
    }
    if let Err(e) = fork::fork_base(&key, name, root, quota_bytes) {
        return err("failed", format!("{e:#}"));
    }
    if let Err(e) = std::fs::create_dir_all(workspace_dir(root, name)) {
        return err("failed", format!("cannot create the workspace: {e}"));
    }
    ok(json!({ "fork": name, "image": image }))
}

fn require(v: Option<u64>, name: &str) -> Result<u64, Response> {
    match v {
        Some(n) if n > 0 => Ok(n),
        _ => Err(err(
            "refused",
            format!("limits.{name} is required: a task without every limit is not run"),
        )),
    }
}

fn do_exec(root: &Path, fork_id: &str, command: Vec<String>, l: &TaskLimits) -> Response {
    if !valid_name(fork_id) {
        return err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]");
    }
    if command.is_empty() {
        return err("bad_request", "command is empty");
    }
    let (memory, cpu_s, wall, disk) = match (
        require(l.memory_bytes, "memory_bytes"),
        require(l.cpu_seconds, "cpu_seconds"),
        require(l.wall_clock_secs, "wall_clock_secs"),
        require(l.disk_bytes, "disk_bytes"),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        (Err(e), ..) | (_, Err(e), ..) | (_, _, Err(e), _) | (_, _, _, Err(e)) => return e,
    };
    let opts = ExecOptions {
        memory: Some(memory),
        cpu_seconds: Some(cpu_s),
        wall_clock: Some(Duration::from_secs(wall)),
        disk_bytes: Some(disk),
        cpus: l.cpus,
        pids: l.pids,
        workspace: Some(workspace_dir(root, fork_id)),
        ..ExecOptions::default()
    };
    match exec::run_exec_outcome(fork_id, &command, root, &opts) {
        Ok(o) => ok(json!({
            "exit_code": o.exit_code,
            "stopped": o.stopped.as_ref().map(|r| json!({
                "reason": serde_json::to_value(r).unwrap_or(Value::Null),
                "message": r.to_string(),
            })),
        })),
        Err(e) => match e.downcast_ref::<Refusal>() {
            Some(r) => err("refused", r.to_string()),
            None if format!("{e:#}").contains("fork not found") => {
                err("not_found", format!("{e:#}"))
            }
            None => err("failed", format!("{e:#}")),
        },
    }
}

fn not_found_or_failed(e: anyhow::Error) -> Response {
    let msg = format!("{e:#}");
    if msg.starts_with("fork not found") {
        err("not_found", msg)
    } else {
        err("failed", msg)
    }
}

/// Answer one request.
pub fn handle(root: &Path, req: Request) -> Response {
    match req {
        Request::Fork {
            cli,
            name,
            quota_bytes,
        } => do_fork(root, &cli, &name, quota_bytes),
        Request::Exec {
            fork,
            command,
            limits,
        } => do_exec(root, &fork, command, &limits),
        Request::Diff { fork } => match valid_name(&fork) {
            false => err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]"),
            true => match diff::diff_entries(&fork, root).and_then(|mut entries| {
                workspace_changes(&workspace_dir(root, &fork), "workspace", &mut entries)?;
                Ok(entries)
            }) {
                Ok(entries) => ok(json!({ "changes": entries })),
                Err(e) => not_found_or_failed(e),
            },
        },
        Request::Du { fork } => match valid_name(&fork) {
            false => err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]"),
            true => match du::du_usage(&fork, root).and_then(|out| {
                let ws = du::walk_upper_bytes(&workspace_dir(root, &fork))?;
                Ok((out, ws))
            }) {
                Ok((out, ws)) => {
                    let mut v = serde_json::to_value(&out).unwrap_or(Value::Null);
                    v["workspace_bytes"] = json!(ws);
                    v["total_bytes"] = json!(out.usage_bytes + ws);
                    ok(v)
                }
                Err(e) => not_found_or_failed(e),
            },
        },
    }
}

fn serve_connection(root: &Path, stream: UnixStream) -> Result<()> {
    let mut writer = stream.try_clone().context("clone the socket")?;
    for line in BufReader::new(stream).lines() {
        let line = line.context("read a request")?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(root, req),
            Err(e) => err("bad_request", format!("not a request: {e}")),
        };
        let mut out = serde_json::to_string(&reply).context("serialize a reply")?;
        out.push('\n');
        writer.write_all(out.as_bytes()).context("write a reply")?;
    }
    Ok(())
}

/// Bind the seam's socket, readable and writable by its owner only.
pub fn bind(socket: &Path) -> Result<UnixListener> {
    if socket.exists() {
        std::fs::remove_file(socket)
            .with_context(|| format!("cannot replace the stale socket {}", socket.display()))?;
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("cannot bind {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .context("cannot restrict the socket to its owner")?;
    Ok(listener)
}

/// Serve connections until the listener fails. One thread per connection.
pub fn serve(listener: UnixListener, root: PathBuf) -> Result<()> {
    let root = Arc::new(root);
    for stream in listener.incoming() {
        let stream = stream.context("accept")?;
        let root = Arc::clone(&root);
        std::thread::spawn(move || {
            if let Err(e) = serve_connection(&root, stream) {
                tracing::warn!(error = %format!("{e:#}"), "service connection ended");
            }
        });
    }
    Ok(())
}

/// The path of the socket under a data root, when the caller names none.
pub fn default_socket(root: &Path) -> PathBuf {
    root.join("service").join("fastenv.sock")
}
