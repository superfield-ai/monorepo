//! The `NativeCiHost` adapter for fastenv's version 1 wire protocol (`ctl-native-ci-wire-adapter`,
//! `docs/technical/ci-sandbox-backends.md`, "The native fastenv backend").
//!
//! ctl links neither fastenv nor melt-runtime (`scripts/product-deps.toml`, strategy section 3 rule 3). This file
//! speaks the documented frames of `crates/fastenv/docs/service-seam.md` ("Transport", "Runtime contract, version
//! 1", "The version 1 lifecycle server, as implemented") over a unix socket with `std` and `serde_json`, the way
//! `melt/crates/melt-flow/src/flowd.rs` speaks flowd's protocol without linking ctl. No library is added: the
//! frame is one JSON line each way, `ring` (already a dependency of this crate) hashes and verifies, and the
//! decision is recorded in `docs/decisions.md`.
//!
//! The mapping, with the rule each step keeps:
//!
//! - `start` is `create`, `prepare`, `activate`. Every request id derives from the job id, so a restarted
//!   controller sends the same ids and the server answers from its record: one incarnation, nothing started twice.
//!   A reply that does not carry the request id and body digest that were sent is `Unknown`, never success.
//! - `observe` is the `snapshot` query. A missing service is `Absent`. A missed exit stays `Unobserved`.
//! - `stop` names the exact incarnation.
//! - `receipt` asks the server to `attest` the exit. fastenv serves no `attest` yet (seam document, "Owner
//!   decision state": the receipt wire message is an open owner decision). The frame used here is ctl's proposal
//!   and is exercised only against the fixture server. Against a server that does not advertise `attest` the
//!   answer is `Unsupported`. With a provider key enrolled the runner turns that into `Unknown`, never green.
//!   With none enrolled the observed exit is advisory evidence (owner decision, 31 October 2026), labelled so.
//! - `spec` sends every limit bounded (`limits_of`): the real server refuses a null `limits.cpus` at `prepare`
//!   as `unbounded-limit`. `tests/fixtures/native_ci_job_spec.json` is the spec fastenv's own test drives through
//!   create and prepare on the real server.
//!
//! The scheme of a frame that carries a secret: the grant token is read from a file by the caller and is never
//! logged, never put in an error and never put in an outcome.
//!
//! [`readiness`] is the one place that decides whether `backend_available(Fastenv)` may answer true. It names the
//! first missing piece: the adapter, the installed launcher features, the grant token, the server's version 1
//! capabilities.

use crate::native_ci::{
    sha256_hex, HostCapabilities, HostError, HostExit, HostObservation, HostPhase, NativeCiHost,
    NativeCiRequest,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The wire major version this adapter speaks.
pub const WIRE_VERSION: u32 = 1;
/// The frame bound of the seam document (1 MiB).
pub const MAX_FRAME_BYTES: usize = 1 << 20;
/// The launcher the production fastenv server runs jobs through (`crates/fastenv/src/grant.rs`, `GRANT_PATH`).
pub const LAUNCHER_PATH: &str = "/usr/local/libexec/fastenv/fastenv-ns";
/// The default socket of `fastenv serve` (seam document, "Transport").
pub const DEFAULT_SOCKET: &str = "/var/lib/fastenv/service/fastenv.sock";
/// Launcher features a native CI job needs: the prepare barrier and the mapped user.
pub const REQUIRED_LAUNCHER_FEATURES: [&str; 2] = ["barrier", "map-user"];
/// Mutations the adapter sends. A server that does not list all of them cannot run a job.
pub const REQUIRED_OPERATIONS: [&str; 5] = ["create", "prepare", "activate", "stop", "remove"];
/// This crate contains the adapter. Readiness reports it first so the missing piece is never silent.
pub const ADAPTER_PRESENT: bool = true;

// ---- transport -------------------------------------------------------------

/// A failed exchange and whether the request line reached the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireIoError {
    pub sent: bool,
    pub message: String,
}

/// One request line out, one reply line back.
pub trait WireIo: Send {
    fn exchange(&mut self, line: &str) -> Result<String, WireIoError>;
}

/// The unix socket of `fastenv serve`.
pub struct UnixLines {
    reader: BufReader<UnixStream>,
}

impl UnixLines {
    /// Connects through `forge_uds`, so a socket path past the 107-byte `sun_path` limit still reaches the
    /// server (`forge-uds-native-wire-direct-connect`).
    pub fn connect(path: &Path) -> std::io::Result<UnixLines> {
        Ok(UnixLines {
            reader: BufReader::new(forge_uds::connect(path)?),
        })
    }
}

impl WireIo for UnixLines {
    fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
        let w = self.reader.get_mut();
        w.write_all(line.as_bytes())
            .and_then(|()| w.write_all(b"\n"))
            .and_then(|()| w.flush())
            .map_err(|e| WireIoError {
                sent: false,
                message: e.to_string(),
            })?;
        let mut reply = String::new();
        match (&mut self.reader)
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_line(&mut reply)
        {
            Ok(0) => Err(WireIoError {
                sent: true,
                message: "the peer closed before replying".into(),
            }),
            Ok(_) if reply.len() > MAX_FRAME_BYTES => Err(WireIoError {
                sent: true,
                message: "the reply exceeds the frame bound".into(),
            }),
            Ok(_) => Ok(reply.trim_end().to_owned()),
            Err(e) => Err(WireIoError {
                sent: true,
                message: e.to_string(),
            }),
        }
    }
}

// ---- frames ----------------------------------------------------------------

/// JSON with object keys sorted and no whitespace: the form the server digests (`backend::canonical_json`).
pub fn canonical_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical_json(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The digest the server records for a request: everything but the session and request ids.
pub fn body_digest(scope: &Value, incarnation: &Value, body: &Value) -> String {
    let v = json!({
        "scope": scope,
        "expected_generation": Value::Null,
        "incarnation": incarnation,
        "body": body,
    });
    let mut out = String::new();
    canonical_json(&v, &mut out);
    let d = ring::digest::digest(&ring::digest::SHA256, out.as_bytes());
    format!("sha256:{}", crate::native_ci::hex(d.as_ref()))
}

/// A UUID derived from the parts, so the same job always sends the same ids.
pub fn derived_uuid(parts: &[&str]) -> String {
    let h = sha256_hex(parts);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// A deployment or service label: 1 to 64 of `[A-Za-z0-9_-]`.
pub fn label(s: &str) -> String {
    let mut l: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if l.is_empty() {
        l.push('_');
    }
    l
}

/// What the server advertised at negotiation. Only what the adapter reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WireCapabilities {
    pub version: u32,
    pub profiles: Vec<String>,
    pub operations: Vec<String>,
    pub egress_endpoints: Vec<String>,
    pub tiers: Vec<String>,
    pub credential_modes: Vec<String>,
    pub disk_hard: bool,
    /// `capabilities.volumes`: the server proves volume mounts. The version 1 `Capabilities` report names none
    /// today, so this is false against the installed server.
    pub volumes: bool,
    pub max_frame_bytes: usize,
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl WireCapabilities {
    pub fn parse(result: &Value) -> Result<WireCapabilities, String> {
        let version = result
            .get("version")
            .and_then(Value::as_u64)
            .ok_or("the negotiation reply names no version")? as u32;
        let c = result
            .get("capabilities")
            .ok_or("the negotiation reply carries no capabilities")?;
        let versions: Vec<u64> = c
            .get("protocol_versions")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        if !versions.contains(&(version as u64)) {
            return Err(format!(
                "the server negotiated version {version} but advertises {versions:?}"
            ));
        }
        Ok(WireCapabilities {
            version,
            profiles: strings(c, "profiles"),
            operations: strings(c, "operations"),
            egress_endpoints: strings(c, "egress_endpoints"),
            tiers: strings(c, "tiers"),
            credential_modes: strings(c, "credential_modes"),
            disk_hard: c.get("disk").and_then(Value::as_str) == Some("hard"),
            volumes: c.get("volumes").and_then(Value::as_bool).unwrap_or(false),
            max_frame_bytes: c
                .pointer("/bounds/max_frame_bytes")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(MAX_FRAME_BYTES),
        })
    }

    pub(crate) fn lists(&self, op: &str) -> bool {
        self.operations.iter().any(|o| o == op)
    }
}

/// An error reply, as the adapter understands it.
pub(crate) fn error_of(reply: &Value) -> HostError {
    let e = reply.get("error");
    let msg = e
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("no message")
        .to_string();
    if let Some(r) = e.and_then(|e| e.get("refusal")) {
        let field = r
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("request")
            .to_string();
        let reason = r
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or(&msg)
            .to_string();
        return HostError::Unsupported { field, reason };
    }
    match e.and_then(|e| e.get("kind")).and_then(Value::as_str) {
        Some("refused") | Some("bad_request") => HostError::Unsupported {
            field: "request".into(),
            reason: msg,
        },
        _ => HostError::Failed(msg),
    }
}

// ---- the host --------------------------------------------------------------

/// The scope a job lives in: labels, never authority. The principal derives from the enrolled peer.
#[derive(Debug, Clone)]
pub struct WireScope {
    pub deployment_id: String,
}

/// `NativeCiHost` over one connection to the fastenv server.
pub struct WireHost<T: WireIo> {
    io: Mutex<T>,
    token: String,
    caps: WireCapabilities,
    launcher_features: Vec<String>,
    scope: WireScope,
}

impl<T: WireIo> WireHost<T> {
    /// Negotiate version 1 presenting `token`, and read the server's capabilities. The token is a secret.
    pub fn connect(
        mut io: T,
        token: &str,
        launcher_features: Vec<String>,
        scope: WireScope,
    ) -> Result<WireHost<T>, HostError> {
        let hello = json!({
            "op": "capabilities",
            "hello": { "versions": [WIRE_VERSION] },
            "token": token,
        })
        .to_string();
        let reply = io.exchange(&hello).map_err(|e| {
            if e.sent {
                HostError::Unknown(format!("negotiation: {}", e.message))
            } else {
                HostError::Unavailable(e.message)
            }
        })?;
        let v: Value = serde_json::from_str(&reply)
            .map_err(|e| HostError::Failed(format!("negotiation reply is not JSON: {e}")))?;
        if v.get("ok") != Some(&Value::Bool(true)) {
            return Err(error_of(&v));
        }
        let caps = WireCapabilities::parse(v.get("result").unwrap_or(&Value::Null))
            .map_err(HostError::Failed)?;
        if caps.version != WIRE_VERSION {
            return Err(HostError::Unsupported {
                field: "protocol".into(),
                reason: format!(
                    "the server negotiated version {}, this adapter speaks {WIRE_VERSION}",
                    caps.version
                ),
            });
        }
        Ok(WireHost {
            io: Mutex::new(io),
            token: token.to_string(),
            caps,
            launcher_features,
            scope,
        })
    }

    pub fn wire_capabilities(&self) -> &WireCapabilities {
        &self.caps
    }

    pub(crate) fn deployment_id(&self) -> &str {
        &self.scope.deployment_id
    }

    pub(crate) fn launcher_features(&self) -> &[String] {
        &self.launcher_features
    }

    pub(crate) fn scope_value(&self, service: &str) -> Value {
        json!({ "deployment_id": self.scope.deployment_id, "service_id": label(service) })
    }

    /// Send one line with the token. `Ok(reply)` is a parsed reply object of either kind.
    pub(crate) fn call(&self, mut line: Value) -> Result<Value, HostError> {
        line["token"] = Value::String(self.token.clone());
        let text = line.to_string();
        if text.len() > self.caps.max_frame_bytes {
            return Err(HostError::Unsupported {
                field: "frame".into(),
                reason: format!("{} bytes exceeds the frame bound", text.len()),
            });
        }
        let reply = self
            .io
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .exchange(&text);
        match reply {
            Err(WireIoError {
                sent: false,
                message,
            }) => Err(HostError::Unavailable(message)),
            // Written, no usable reply: the effect is not known and the line is never resent.
            Err(WireIoError {
                sent: true,
                message,
            }) => Err(HostError::Unknown(format!(
                "no reply after the request was sent: {message}"
            ))),
            Ok(r) => serde_json::from_str(&r)
                .map_err(|e| HostError::Unknown(format!("the reply is not JSON: {e}"))),
        }
    }

    /// Submit one mutation. Success is `state: succeeded` on a reply that carries the request id and body digest
    /// that were sent. Anything else is a refusal, a failure or `Unknown`.
    fn submit(
        &self,
        job_id: &str,
        purpose: &str,
        incarnation: Option<&str>,
        body: Value,
    ) -> Result<Value, HostError> {
        self.submit_at(job_id, self.scope_value(job_id), purpose, incarnation, body)
    }

    /// `submit` for an explicit scope value. The request and session ids derive from `key`.
    pub(crate) fn submit_at(
        &self,
        job_id: &str,
        scope: Value,
        purpose: &str,
        incarnation: Option<&str>,
        body: Value,
    ) -> Result<Value, HostError> {
        let inc = incarnation.map_or(Value::Null, |i| Value::String(i.into()));
        let request = derived_uuid(&["native-ci-request", job_id, purpose]);
        let session = derived_uuid(&["native-ci-session", job_id]);
        let digest = body_digest(&scope, &inc, &body);
        let reply = self.call(json!({
            "protocol": WIRE_VERSION,
            "session": session,
            "request": request,
            "scope": scope,
            "expected_generation": Value::Null,
            "incarnation": inc,
            "body": body,
        }))?;
        if reply.get("ok") != Some(&Value::Bool(true)) {
            return Err(error_of(&reply));
        }
        let op = reply.get("result").unwrap_or(&Value::Null);
        if op.get("request").and_then(Value::as_str) != Some(request.as_str())
            || op.get("digest").and_then(Value::as_str) != Some(digest.as_str())
        {
            return Err(HostError::Unknown(format!(
                "the reply to {purpose} does not answer the request that was sent"
            )));
        }
        let reason = || {
            op.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("no reason")
                .to_string()
        };
        match op.get("state").and_then(Value::as_str) {
            Some("succeeded") => Ok(op.get("result").cloned().unwrap_or(Value::Null)),
            Some("failed") => Err(HostError::Failed(format!("{purpose}: {}", reason()))),
            Some("unknown") => Err(HostError::Unknown(format!("{purpose}: {}", reason()))),
            Some("pending") => Err(HostError::Unknown(format!(
                "{purpose} is still pending and its outcome is not known"
            ))),
            other => Err(HostError::Unknown(format!(
                "{purpose} reply has state {other:?}"
            ))),
        }
    }

    /// The `remove` mutation against the exact incarnation `observe` named.
    pub(crate) fn submit_remove(&self, job_id: &str, incarnation: &str) -> Result<(), HostError> {
        self.submit(
            job_id,
            &format!("remove-{incarnation}"),
            Some(incarnation),
            json!({ "op": "remove" }),
        )
        .map(|_| ())
    }

    pub(crate) fn spec(&self, r: &NativeCiRequest) -> Value {
        let env: serde_json::Map<String, Value> = r
            .env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        json!({
            "image": { "repository": r.image_repository, "digest": r.image_digest },
            "command": r.command,
            "env": env,
            "network": { "egress": r.egress, "ingress": [] },
            "limits": limits_of(r),
            "tier": "grant",
            "profile": r.profile,
            "credentials": { "mode": "none" },
            "volumes": r.mounts.iter().map(|m| json!({
                "name": m.volume, "path": m.path, "read_only": m.read_only,
            })).collect::<Vec<_>>(),
            "files": [],
            "readiness": Value::Null,
        })
    }
}

/// CPUs a native job is given. The real server admits a workload only with every bound above zero
/// (`limits.cpus: unbounded-limit` otherwise), so no limit is ever sent as null.
pub const JOB_CPUS: f64 = 2.0;
/// Process bound when the request names none. See [`JOB_CPUS`].
pub const DEFAULT_PIDS: u64 = 1024;

/// The `limits` object of a job spec: every bound present and above zero.
pub fn limits_of(r: &NativeCiRequest) -> Value {
    json!({
        "memory_bytes": r.memory_bytes,
        "cpus": JOB_CPUS,
        "pids": r.pids.filter(|n| *n > 0).unwrap_or(DEFAULT_PIDS),
        "disk_bytes": r.storage_bytes,
        "wall_clock_secs": r.wall_clock_secs,
    })
}

fn map_lifecycle(s: &str) -> HostPhase {
    match s {
        "created" | "preparing" | "prepared" | "activating" => HostPhase::Starting,
        "running" => HostPhase::Running,
        "stopping" => HostPhase::Stopping,
        "exited" => HostPhase::Exited,
        "removed" => HostPhase::Removed,
        "failed" => HostPhase::Failed,
        _ => HostPhase::Uncertain,
    }
}

fn map_exit(v: &Value) -> Option<HostExit> {
    if v.is_null() {
        return None;
    }
    if v.as_str() == Some("unobserved") {
        return Some(HostExit::Unobserved);
    }
    if let Some(c) = v.get("code").and_then(Value::as_i64) {
        return Some(HostExit::Code(c as i32));
    }
    if let Some(s) = v.get("signal").and_then(Value::as_i64) {
        return Some(HostExit::Signal(s as i32));
    }
    // An exit the adapter cannot read is not a code.
    Some(HostExit::Unobserved)
}

impl<T: WireIo> NativeCiHost for WireHost<T> {
    fn capabilities(&self) -> Result<HostCapabilities, HostError> {
        Ok(HostCapabilities {
            profiles: self.caps.profiles.clone(),
            endpoints: self.caps.egress_endpoints.clone(),
            mounts: self.caps.volumes,
            storage_limit: self.caps.disk_hard,
            user_mapping: self.launcher_features.iter().any(|f| f == "map-user"),
            nested: crate::native_nest_wire::nested_support(&self.caps, &self.launcher_features),
        })
    }

    fn start(&self, id: &str, request: &NativeCiRequest) -> Result<String, HostError> {
        for op in ["create", "prepare", "activate"] {
            if !self.caps.lists(op) {
                return Err(HostError::Unsupported {
                    field: "operations".into(),
                    reason: format!("the server does not serve {op}"),
                });
            }
        }
        self.submit(
            id,
            "create",
            None,
            json!({ "op": "create", "spec": self.spec(request) }),
        )?;
        let prepared = self.submit(id, "prepare", None, json!({ "op": "prepare" }))?;
        let incarnation = prepared
            .get("incarnation")
            .and_then(Value::as_str)
            .ok_or_else(|| HostError::Unknown("prepare named no incarnation".into()))?
            .to_string();
        self.submit(
            id,
            "activate",
            Some(&incarnation),
            json!({ "op": "activate" }),
        )?;
        Ok(incarnation)
    }

    fn observe(&self, id: &str) -> Result<HostObservation, HostError> {
        let reply = self.call(json!({
            "protocol": WIRE_VERSION,
            "query": "snapshot",
            "scope": self.scope_value(id),
        }))?;
        if reply.get("ok") != Some(&Value::Bool(true)) {
            return Err(error_of(&reply));
        }
        let services = reply
            .pointer("/result/services")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let wanted = self.scope_value(id);
        let Some(view) = services.iter().find(|s| s.get("scope") == Some(&wanted)) else {
            return Ok(HostObservation {
                phase: HostPhase::Absent,
                incarnation: None,
                exit: None,
            });
        };
        let phase = view
            .get("lifecycle")
            .and_then(Value::as_str)
            .map_or(HostPhase::Uncertain, map_lifecycle);
        Ok(HostObservation {
            phase,
            incarnation: view
                .get("incarnation")
                .and_then(Value::as_str)
                .map(str::to_string),
            exit: map_exit(view.get("exit").unwrap_or(&Value::Null)),
        })
    }

    fn receipt(&self, incarnation: &str) -> Result<Option<Vec<u8>>, HostError> {
        if !self.caps.lists("attest") {
            return Err(HostError::Unsupported {
                field: "receipt".into(),
                reason:
                    "the server serves no attest, so no provider receipt exists to authenticate"
                        .into(),
            });
        }
        let reply = self.call(json!({
            "protocol": WIRE_VERSION,
            "query": "attest",
            "incarnation": incarnation,
        }))?;
        if reply.get("ok") != Some(&Value::Bool(true)) {
            return Err(error_of(&reply));
        }
        match reply.pointer("/result/receipt") {
            None | Some(Value::Null) => Ok(None),
            Some(r) => Ok(Some(r.to_string().into_bytes())),
        }
    }

    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), HostError> {
        self.submit(
            id,
            &format!("stop-{incarnation}"),
            Some(incarnation),
            json!({ "op": "stop", "grace_secs": grace_secs }),
        )
        .map(|_| ())
    }
}

// ---- readiness -------------------------------------------------------------

/// Where to look for the installed pieces.
#[derive(Debug, Clone)]
pub struct Probe {
    pub socket: PathBuf,
    pub launcher: PathBuf,
    /// The job-scoped grant token, if the operator provided one.
    pub token: Option<String>,
}

impl Probe {
    /// `FASTENV_SOCKET`, `FASTENV_GRANT_TOKEN_FILE`, and the production launcher path.
    pub fn from_env() -> Probe {
        let token = std::env::var_os("FASTENV_GRANT_TOKEN_FILE")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Probe {
            socket: std::env::var_os("FASTENV_SOCKET")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET)),
            launcher: PathBuf::from(LAUNCHER_PATH),
            token,
        }
    }
}

/// The features `fastenv-ns features` lists. An absent or failing launcher is an error that names it.
pub fn launcher_features(launcher: &Path) -> Result<Vec<String>, String> {
    let out = std::process::Command::new(launcher)
        .arg("features")
        .output()
        .map_err(|e| {
            format!(
                "the fastenv launcher at {} cannot run: {e}",
                launcher.display()
            )
        })?;
    if !out.status.success() {
        return Err(format!(
            "the fastenv launcher at {} failed `features` ({}): {}",
            launcher.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect())
}

/// What a ready backend proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// The server serves `attest`. When false every run is advisory evidence.
    pub attested: bool,
    pub launcher_features: Vec<String>,
    pub capabilities: WireCapabilities,
}

/// `Ok` only when the adapter, the installed launcher, the grant token and a version 1 server with everything the
/// adapter needs are all present. Otherwise `Err` names the first missing piece. This is the only authority for
/// `backend_available(Fastenv)`.
pub fn readiness(probe: &Probe) -> Result<Ready, String> {
    if !ADAPTER_PRESENT {
        return Err("missing piece: the NativeCiHost wire adapter".into());
    }
    let features = launcher_features(&probe.launcher)
        .map_err(|e| format!("missing piece: installed launcher: {e}"))?;
    for need in REQUIRED_LAUNCHER_FEATURES {
        if !features.iter().any(|f| f == need) {
            return Err(format!(
                "missing piece: launcher feature `{need}` (the installed launcher lists: {}); reinstall fastenv-ns",
                features.join(" ")
            ));
        }
    }
    let Some(token) = &probe.token else {
        return Err("missing piece: a grant token (no operator command issues one; set FASTENV_GRANT_TOKEN_FILE)".into());
    };
    let io = UnixLines::connect(&probe.socket).map_err(|e| {
        format!(
            "missing piece: a fastenv server on {}: {e}",
            probe.socket.display()
        )
    })?;
    let host = WireHost::connect(
        io,
        token,
        features.clone(),
        WireScope {
            deployment_id: "probe".into(),
        },
    )
    .map_err(|e| {
        format!("missing piece: a fastenv server that speaks version {WIRE_VERSION}: {e:?}")
    })?;
    let caps = host.wire_capabilities().clone();
    for op in REQUIRED_OPERATIONS {
        if !caps.lists(op) {
            return Err(format!("missing piece: server operation `{op}`"));
        }
    }
    if !caps
        .profiles
        .iter()
        .any(|p| p == crate::native_ci::NATIVE_CI_PROFILE)
    {
        return Err(format!(
            "missing piece: server profile `{}`",
            crate::native_ci::NATIVE_CI_PROFILE
        ));
    }
    if !caps.tiers.iter().any(|t| t == "grant") {
        return Err("missing piece: server tier `grant`".into());
    }
    if !caps.disk_hard {
        return Err("missing piece: a hard disk bound".into());
    }
    if !caps.volumes {
        return Err(
            "missing piece: volume mounts (the server's capabilities do not report them)".into(),
        );
    }
    // `attest` is not required (owner decision, 31 October 2026): a server that serves none runs jobs whose
    // evidence is advisory. `Ready::attested` says which tier the backend can offer.
    Ok(Ready {
        attested: caps.lists("attest"),
        launcher_features: features,
        capabilities: caps,
    })
}

// ---- process inventory ------------------------------------------------------

/// One live process whose command line contains a marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub cmdline: String,
}

/// The processes on this host whose command line contains `marker`, read from `/proc`. A job carries a unique
/// marker in its command, so an inventory before and after shows what a stop left behind. The reader's own
/// process is never listed.
pub fn process_inventory(marker: &str) -> Vec<ProcessEntry> {
    let me = std::process::id();
    let mut found = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return found;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ");
        // A zombie has an empty command line and is not running anything.
        if cmdline.contains(marker) {
            found.push(ProcessEntry { pid, cmdline });
        }
    }
    found.sort_by_key(|p| p.pid);
    found
}

#[cfg(test)]
#[path = "native_wire_tests.rs"]
mod native_wire_tests;
