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

// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: library code importing `exec`; a delete or
// feature flag of that module (lib.rs marker) forces this import and its uses to change.
use crate::exec::ExecOptions;
use crate::grant::Refusal;
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: library code importing `registry`; a delete or
// feature flag of that module (lib.rs marker) forces this import and its uses to change.
use crate::registry::{Registry, RegistryError};
use crate::telemetry::{self, JobTrace, Step, Telemetry};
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
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub disk_inodes: Option<u64>,
}

/// The caller's trace: the `traceparent` header value, the run, and the
/// boundary key (tenant plus repository). A malformed one is ignored, so the
/// task runs without a span.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraceRequest {
    pub traceparent: String,
    pub run_id: String,
    pub tenant: String,
    pub repository: String,
}

impl TraceRequest {
    fn job(&self) -> Option<JobTrace> {
        JobTrace::new(
            &self.traceparent,
            &self.run_id,
            &self.tenant,
            &self.repository,
        )
    }
}

fn job_of(t: &Option<TraceRequest>) -> Option<JobTrace> {
    t.as_ref().and_then(TraceRequest::job)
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
        #[serde(default)]
        trace: Option<TraceRequest>,
    },
    Exec {
        fork: String,
        command: Vec<String>,
        limits: TaskLimits,
        #[serde(default)]
        trace: Option<TraceRequest>,
    },
    Diff {
        fork: String,
        #[serde(default)]
        trace: Option<TraceRequest>,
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
pub fn workspace_dir(root: &Path, fork_id: &str) -> PathBuf {
    root.join("forks").join(fork_id).join("workspace")
}

/// The task's spool directory for capture spools and staging.
pub fn spool_dir(root: &Path, fork_id: &str) -> PathBuf {
    root.join("forks").join(fork_id).join("spool")
}

/// The fork's upper directory for writable layers.
pub fn upper_dir(root: &Path, fork_id: &str) -> PathBuf {
    root.join("forks").join(fork_id).join("upper")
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

fn do_fork(
    tel: &Telemetry,
    root: &Path,
    cli: &str,
    name: &str,
    quota_bytes: Option<u64>,
    trace: &Option<TraceRequest>,
) -> Response {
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
    let forked = telemetry::traced(tel, job_of(trace).as_ref(), Step::Fork, || {
        fork::fork_base(&key, name, root, quota_bytes)?;
        std::fs::create_dir_all(workspace_dir(root, name))
            .context("cannot create the workspace")?;
        std::fs::create_dir_all(spool_dir(root, name)).context("cannot create the spool")
    });
    if let Err(e) = forked {
        return err("failed", format!("{e:#}"));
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

fn do_exec(
    tel: &Telemetry,
    root: &Path,
    fork_id: &str,
    command: Vec<String>,
    l: &TaskLimits,
    trace: &Option<TraceRequest>,
) -> Response {
    if !valid_name(fork_id) {
        return err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]");
    }
    if command.is_empty() {
        return err("bad_request", "command is empty");
    }
    if let Some(profile) = &l.profile {
        if crate::quota::is_hostile_writer_profile(profile)
            && !crate::quota::has_hard_storage_bound(root, fork_id)
        {
            return err(
                "refused",
                format!(
                    "profile '{profile}' requires hard disk bounds; host has only observed storage without proven bound (disk:hard missing)"
                ),
            );
        }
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
        trace: job_of(trace),
        ..ExecOptions::default()
    };
    match telemetry::exec_traced(tel, fork_id, &command, root, &opts) {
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

/// Answer one request, with no telemetry sink.
pub fn handle(root: &Path, req: Request) -> Response {
    handle_traced(root, req, &Telemetry::disabled())
}

/// Answer one request. A request that carries a trace emits one span through
/// `tel`. A sink that fails never changes the reply.
pub fn handle_traced(root: &Path, req: Request, tel: &Telemetry) -> Response {
    match req {
        Request::Fork {
            cli,
            name,
            quota_bytes,
            trace,
        } => do_fork(tel, root, &cli, &name, quota_bytes, &trace),
        Request::Exec {
            fork,
            command,
            limits,
            trace,
        } => do_exec(tel, root, &fork, command, &limits, &trace),
        Request::Diff { fork, trace } => match valid_name(&fork) {
            false => err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]"),
            true => match telemetry::traced(tel, job_of(&trace).as_ref(), Step::Diff, || {
                let mut entries = diff::diff_entries(&fork, root)?;
                workspace_changes(&workspace_dir(root, &fork), "workspace", &mut entries)?;
                Ok(entries)
            }) {
                Ok(entries) => ok(json!({ "changes": entries })),
                Err(e) => not_found_or_failed(e),
            },
        },
        Request::Du { fork } => match valid_name(&fork) {
            false => err("bad_request", "fork must be 1 to 64 of [A-Za-z0-9_-]"),
            true => match du::du_usage(&fork, root).map(|out| {
                let ws = du::walk_upper_bytes(&workspace_dir(root, &fork)).unwrap_or(0);
                let sp = du::walk_upper_bytes(&spool_dir(root, &fork)).unwrap_or(0);
                let (_, up_i) =
                    du::walk_upper_stats(&upper_dir(root, &fork)).unwrap_or((out.usage_bytes, 0));
                let (_, ws_i) =
                    du::walk_upper_stats(&workspace_dir(root, &fork)).unwrap_or((ws, 0));
                let (_, sp_i) = du::walk_upper_stats(&spool_dir(root, &fork)).unwrap_or((sp, 0));
                (out, ws, sp, up_i + ws_i + sp_i)
            }) {
                Ok((out, ws, sp, total_inodes)) => {
                    let mut v = serde_json::to_value(&out).unwrap_or(Value::Null);
                    v["workspace_bytes"] = json!(ws);
                    v["spool_bytes"] = json!(sp);
                    v["total_bytes"] = json!(out.usage_bytes + ws + sp);
                    v["total_inodes"] = json!(total_inodes);
                    ok(v)
                }
                Err(e) => not_found_or_failed(e),
            },
        },
    }
}

// SCOUT(fastenv-one-verb-reader-for-gate-and-server) DOC: this ungated, unbounded version 0 loop
// (no token, `BufReader::lines` with no line bound) is reached only when the operator opts in to
// the version 0 socket; say so in the doc comment of `serve` and in service-seam.md "Transport".
fn serve_connection(root: &Path, tel: &Telemetry, stream: UnixStream) -> Result<()> {
    let mut writer = stream.try_clone().context("clone the socket")?;
    for line in BufReader::new(stream).lines() {
        let line = line.context("read a request")?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle_traced(root, req, tel),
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
    let tel = Arc::new(Telemetry::from_env());
    for stream in listener.incoming() {
        let stream = stream.context("accept")?;
        let root = Arc::clone(&root);
        let tel = Arc::clone(&tel);
        std::thread::spawn(move || {
            if let Err(e) = serve_connection(&root, &tel, stream) {
                tracing::warn!(error = %format!("{e:#}"), "service connection ended");
            }
        });
    }
    Ok(())
}

// SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: once `fastenv serve` binds the
// version 0 socket only on an explicit `--socket`, this default has no caller (main.rs Serve arm).
/// The path of the socket under a data root, when the caller names none.
pub fn default_socket(root: &Path) -> PathBuf {
    root.join("service").join("fastenv.sock")
}

// ---- the socket grant gate (feature `fastenv-socket-grant`) -------------------
//
// Kept apart from the version 0 code above. A gated service carries no
// authority in a connection: every request line presents a signed token that
// `socket_grant` checks against the peer, the scope and the budget. Version 1
// operations have no server yet, so a gated line that is not a version 0
// request is `bad_request` after it passes the gate.

/// Serve connections behind the socket grant. One thread per connection.
pub fn serve_gated(
    listener: UnixListener,
    root: PathBuf,
    auth: Arc<crate::socket_grant::Authority>,
) -> Result<()> {
    // Before the first accept, so that no request byte arrives without the
    // credentials of the process that sent it.
    crate::socket_grant::enable_passcred(&listener).context("enable SO_PASSCRED")?;
    let root = Arc::new(root);
    let tel = Arc::new(Telemetry::from_env());
    for stream in listener.incoming() {
        let stream = stream.context("accept")?;
        let (root, tel, auth) = (Arc::clone(&root), Arc::clone(&tel), Arc::clone(&auth));
        std::thread::spawn(move || {
            if let Err(e) = serve_gated_connection(&root, &tel, &auth, stream) {
                tracing::warn!(error = %format!("{e:#}"), "gated service connection ended");
            }
        });
    }
    Ok(())
}

/// Serve one connection behind the grant. A peer that cannot be pinned is
/// closed without a reply. Every request line is read using bounded framing
/// and authenticates the actual sending process per-request.
pub fn serve_gated_connection(
    root: &Path,
    tel: &Telemetry,
    auth: &Arc<crate::socket_grant::Authority>,
    stream: UnixStream,
) -> Result<()> {
    #[cfg(debug_assertions)]
    {
        serve_gated_connection_with_defeat(
            root,
            tel,
            auth,
            stream,
            crate::socket_grant::Defeat::None,
        )
    }
    #[cfg(not(debug_assertions))]
    {
        serve_gated_connection_impl(root, tel, auth, stream)
    }
}

/// Serve one connection behind the grant with an explicit defeat switch.
#[cfg(debug_assertions)]
pub fn serve_gated_connection_with_defeat(
    root: &Path,
    tel: &Telemetry,
    auth: &Arc<crate::socket_grant::Authority>,
    stream: UnixStream,
    defeat: crate::socket_grant::Defeat,
) -> Result<()> {
    serve_gated_connection_impl(root, tel, auth, stream, defeat)
}

fn serve_gated_connection_impl(
    root: &Path,
    tel: &Telemetry,
    auth: &Arc<crate::socket_grant::Authority>,
    stream: UnixStream,
    #[cfg(debug_assertions)] defeat: crate::socket_grant::Defeat,
) -> Result<()> {
    use crate::socket_grant::{Admit, FramedStreamReader, PeerProof, SenderPeer, TOKEN_INVALID};
    let mut conn = auth
        .connect_stream(&stream)
        .context("cannot pin the peer")?;
    #[cfg(debug_assertions)]
    {
        conn.defeat = defeat;
    }
    let mut writer = stream.try_clone().context("clone the socket")?;
    let mut reader = FramedStreamReader::new(stream).context("enable framed stream reading")?;

    loop {
        let (line, cred) = match reader.next_request() {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "framing error on gated service connection");
                let reply = json!({
                    "ok": false,
                    "error": { "kind": "refused", "message": TOKEN_INVALID }
                });
                if let Ok(mut out) = serde_json::to_string(&reply) {
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes());
                }
                break;
            }
        };
        // The sender is pinned for this line alone. A PID of 0 is a sender
        // the daemon cannot see, and one that is gone cannot be pinned: with
        // no sender, the stream connection refuses as `peer-unverifiable`.
        let sender = u32::try_from(cred.pid)
            .ok()
            .filter(|&pid| pid > 0)
            .and_then(|pid| SenderPeer::of(pid, cred.uid).ok());
        let reply = match conn.admit_sender(&line, sender.as_ref().map(|p| p as &dyn PeerProof)) {
            Admit::Reply(v) => v,
            Admit::Admitted(adm) => {
                let reply = match serde_json::from_value::<Request>(adm.request.clone()) {
                    Ok(req) => handle_traced(root, req, tel),
                    Err(e) => err("bad_request", format!("not a request: {e}")),
                };
                let done = matches!(reply, Response::Ok { .. });
                let v = serde_json::to_value(&reply).context("serialize a reply")?;
                if done {
                    adm.commit();
                }
                v
            }
        };

        let mut out = serde_json::to_string(&reply).context("serialize a reply")?;
        out.push('\n');
        writer.write_all(out.as_bytes()).context("write a reply")?;
        if conn.should_close() {
            break;
        }
    }
    Ok(())
}

// ---- the version 1 lifecycle server (feature `fastenv-wire-lifecycle-server`) ---
//
// Kept apart from the version 0 code above, as the contract is: a connection
// negotiates a major version before any operation, and version 0's
// unversioned `fork`, `exec`, `diff` and `du` keep their meaning. A version 1
// connection speaks `wire_server`, which carries its own gate, journal,
// admission ledger and launcher.

/// Bind `socket` and serve version 1 on it, behind the socket grant. The
/// server reconciled the host before this returns its first reply: `Server::open`
/// runs restart recovery, expires every controller lease the previous daemon
/// held while preserving its replica reservations, and the token authority
/// refuses every request until it completes.
pub fn serve_v1(socket: &Path, server: &Arc<crate::wire_server::Server>) -> Result<()> {
    let listener = bind(socket)?;
    server.serve(listener).context("serve version 1")
}
