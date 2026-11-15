//! The optional MCP interface (ADR 0016, PRD "MCP guard", plan M6).
//!
//! `ccsd-mcp` is a Model Context Protocol server (JSON-RPC 2.0, one message per
//! line on stdio) that gives an agent a small typed tool set over core's
//! existing socket and wire. It is a client of core like any other: it
//! holds no vault, no key and no policy, and core decides each call from the
//! socket's kernel peer UID (`Runtime::mcp_admit`, `Config::mcp_peers`).
//!
//! The tools, and the wire message each one sends:
//!
//! | Tool | Wire | Shows |
//! |------|------|-------|
//! | `inspect_lease` | `ProviderLeasesRequest` (84) | one or all of the caller's provider leases: state, both expiries, scopes, the non-revocable-copy flag. Never a handle or a credential: the wire has no field for one. |
//! | `request_session` | `SessionPrepare` (39) | the id of an inactive session the policy allowed. Delivery is always the CCSD proxy. The nonce is made here. No secret comes back: a prepared session grants nothing until a workload binds it. |
//! | `read_incident_report` | `IncidentReportRequest` (86) | incident rows without the keyed fingerprint. |
//!
//! There is no tool for a secret value, key bytes, a policy change, a revoke
//! or a vault write, and the bridge never sends those messages. Core refuses
//! them from this UID in any case, so a bug here does not widen the interface.
//!
//! Every tool result is bounded in rows and in bytes, and is scanned before it
//! is returned with the reviewed vendor patterns and the entropy rule of
//! `ccsd-scanner`. A result that matches, or that is too large, is replaced by
//! a short error that names no content. This is a second layer: the first is
//! that only allow-listed typed fields are rendered.
//!
//! Honest scope. Built and proven against a fixture runtime over a real
//! socket. The scan is a pattern and entropy check: a secret of an unknown
//! shape and low entropy that a provider put in a scope name would pass it.
//! No MCP client from a vendor was run against it.

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use ccsd_protocol::{self as p, Message};
use ccsd_scanner::{Detector, EntropyRule, Fingerprints};
use serde_json::{json, Map, Value};

use crate::provider_client::{ProviderClient, WireError};

/// The MCP revision this server speaks when the client names none.
pub const PROTOCOL_VERSION: &str = "2024-11-05";
/// Longest request line accepted.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// Most rows a list result carries.
pub const MAX_ROWS: usize = 50;
/// Most bytes of one tool result text.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_PATH_BYTES: usize = 256;
const MAX_SCOPES: usize = 16;
const MAX_SCOPE_BYTES: usize = 128;

/// How the server reaches core.
#[derive(Debug, Clone)]
pub struct McpConfig {
    pub core_socket: PathBuf,
    pub core_timeout: Duration,
    pub max_rows: usize,
    pub max_output_bytes: usize,
}

impl McpConfig {
    pub fn new(core_socket: impl Into<PathBuf>) -> McpConfig {
        McpConfig {
            core_socket: core_socket.into(),
            core_timeout: Duration::from_secs(10),
            max_rows: MAX_ROWS,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }
}

pub struct McpServer {
    cfg: McpConfig,
    client: ProviderClient,
    detector: Detector,
    #[cfg(test)]
    pub(crate) defeat_scrub: bool,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex<const N: usize>(name: &str, v: &str) -> Result<[u8; N], String> {
    let bad = || format!("{name} must be {} hex digits", 2 * N);
    if v.len() != 2 * N || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn lease_state(c: u8) -> &'static str {
    match c {
        p::PROVIDER_LEASE_MINTING => "minting",
        p::PROVIDER_LEASE_ACCEPTED => "accepted",
        p::PROVIDER_LEASE_REJECTED => "rejected",
        p::PROVIDER_LEASE_NOT_ISSUED => "not-issued",
        p::PROVIDER_LEASE_UNKNOWN => "unknown",
        _ => "other",
    }
}

fn lease_revoke(c: u8) -> &'static str {
    match c {
        p::PROVIDER_LEASE_REVOKE_NONE => "none",
        p::PROVIDER_LEASE_REVOKE_ORDERED => "ordered",
        p::PROVIDER_LEASE_REVOKE_CONFIRMED => "confirmed",
        p::PROVIDER_LEASE_REVOKE_PENDING => "pending",
        p::PROVIDER_LEASE_REVOKE_UNSUPPORTED => "unsupported",
        p::PROVIDER_LEASE_REVOKE_FAILED => "failed",
        _ => "other",
    }
}

fn provider_status(c: u8) -> &'static str {
    match c {
        0 => "pending",
        1 => "unsupported",
        2 => "confirmed",
        3 => "failed",
        4 => "expired",
        _ => "other",
    }
}

/// The three tools, as `tools/list` shows them.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "inspect_lease",
            "description": "Show the provider leases this caller may see: state, local and provider expiry, granted scopes and whether a non-revocable copy exists. Never returns a credential.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operation_id": {"type": "string", "description": "32 hex digits. Omit to list every lease."}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "request_session",
            "description": "Ask core, through policy, to prepare a session for a secret path. Returns the session id only. The session grants nothing until a workload binds it. Delivery is always the CCSD proxy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "tier": {"type": "integer", "minimum": 0, "maximum": 2},
                    "assurance": {"type": "integer", "minimum": 0, "maximum": 255},
                    "scopes": {"type": "array", "items": {"type": "string"}},
                    "destination": {"type": "string"},
                    "local_lifetime_secs": {"type": "integer", "minimum": 1},
                    "upstream_lifetime_secs": {"type": "integer", "minimum": 1},
                    "job_deadline": {"type": "integer", "minimum": 1},
                    "service_id": {"type": "string", "description": "32 hex digits"},
                    "incarnation_id": {"type": "string", "description": "32 hex digits"},
                    "digest": {"type": "string", "description": "64 hex digits, the workload digest"}
                },
                "required": ["path", "tier", "local_lifetime_secs", "service_id", "incarnation_id", "digest"],
                "additionalProperties": false
            }
        },
        {
            "name": "read_incident_report",
            "description": "Read the leak incident report. Rows carry the source, position, lease and the local and provider revocation status. No fingerprint and no matched bytes.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }
    ])
}

impl McpServer {
    pub fn new(cfg: McpConfig) -> McpServer {
        let mut key = [0u8; 32];
        // A failed draw leaves a zero key. The key only keys a digest set that
        // holds nothing here, so no result depends on it.
        let _ = getrandom::fill(&mut key);
        let detector = Detector::new(Fingerprints::new(key))
            .with_vendor_patterns()
            .with_entropy(EntropyRule {
                min_len: 32,
                // Hex text tops out at 4.0 bits per byte, so a lease id or a
                // digest never matches.
                min_bits: 4.3,
            });
        let mut client = ProviderClient::new(cfg.core_socket.clone());
        client.timeout = cfg.core_timeout;
        McpServer {
            cfg,
            client,
            detector,
            #[cfg(test)]
            defeat_scrub: false,
        }
    }

    /// Serves JSON-RPC lines from `input` until it ends. A line over
    /// [`MAX_LINE_BYTES`] ends the session after one error reply.
    pub fn serve<R: BufRead, W: Write>(&self, mut input: R, mut output: W) -> std::io::Result<()> {
        loop {
            let mut line = Vec::new();
            let n = (&mut input)
                .take(MAX_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)?;
            if n == 0 {
                return Ok(());
            }
            if line.len() > MAX_LINE_BYTES && line.last() != Some(&b'\n') {
                let e = error_reply(Value::Null, -32600, "request line too long");
                writeln!(output, "{e}")?;
                return output.flush();
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(text) {
                writeln!(output, "{reply}")?;
                output.flush()?;
            }
        }
    }

    /// One JSON-RPC message in, at most one reply out. A notification has none.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Some(error_reply(Value::Null, -32700, "parse error"));
        };
        let Some(obj) = v.as_object() else {
            return Some(error_reply(Value::Null, -32600, "a request is an object"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(error_reply(id.unwrap_or(Value::Null), -32600, "no method"));
        };
        let Some(id) = id else {
            // A notification gets no reply, whatever it is.
            return None;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|v| v.len() <= 32)
                    .unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ccsd-mcp", "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_definitions()})),
            "tools/call" => self.call_tool(&params),
            _ => Err((-32601, "method not found".to_string())),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}).to_string(),
            Err((code, msg)) => error_reply(id, code, &msg),
        })
    }

    fn call_tool(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "no tool name".to_string()))?;
        let empty = Map::new();
        let args = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(m)) => m,
            Some(_) => return Err((-32602, "arguments is not an object".into())),
        };
        let outcome = match name {
            "inspect_lease" => self.inspect_lease(args),
            "request_session" => self.request_session(args),
            "read_incident_report" => self.read_incident_report(args),
            _ => return Err((-32602, "unknown tool".into())),
        };
        Ok(self.finish(outcome))
    }

    /// Bounds and scans a tool outcome and wraps it as an MCP tool result.
    fn finish(&self, outcome: Result<Value, String>) -> Value {
        let (text, is_error) = match outcome {
            Ok(v) => (v.to_string(), false),
            Err(e) => (json!({"error": e}).to_string(), true),
        };
        let withheld = |why: &str| {
            json!({
                "content": [{"type": "text", "text": json!({"error": why}).to_string()}],
                "isError": true
            })
        };
        if text.len() > self.cfg.max_output_bytes {
            return withheld("output withheld: over the size bound");
        }
        #[cfg(test)]
        let scan = !self.defeat_scrub;
        #[cfg(not(test))]
        let scan = true;
        if scan {
            let s = self.detector.scan(text.as_bytes());
            if !s.findings.is_empty() || !s.incomplete.is_empty() {
                return withheld("output withheld: it matched a secret pattern");
            }
        }
        json!({"content": [{"type": "text", "text": text}], "isError": is_error})
    }

    fn ask(&self, m: Message) -> Result<Message, String> {
        self.client.call(m).map_err(|e| match e {
            WireError::Transport => "core is not reachable".to_string(),
            WireError::Refused(r) => format!("core refused: {r}"),
            WireError::Unexpected => "core sent an unexpected reply".to_string(),
        })
    }

    fn inspect_lease(&self, args: &Map<String, Value>) -> Result<Value, String> {
        no_extra(args, &["operation_id"])?;
        let want = match args.get("operation_id") {
            None => None,
            Some(Value::String(s)) => Some(unhex::<16>("operation_id", s)?),
            Some(_) => return Err("operation_id must be a string".into()),
        };
        let Message::ProviderLeases { leases } = self.ask(Message::ProviderLeasesRequest)? else {
            return Err("core sent an unexpected reply".into());
        };
        let total = leases.len();
        let rows: Vec<Value> = leases
            .iter()
            .filter(|l| want.is_none_or(|w| l.operation_id == w))
            .take(self.cfg.max_rows)
            .map(|l| {
                json!({
                    "operation_id": hex(&l.operation_id),
                    "session_id": hex(&l.session_id),
                    "state": lease_state(l.state),
                    "violation": l.violation,
                    "revoke": lease_revoke(l.revoke),
                    "local_expires_at": l.local_expires_at,
                    "provider_expires_at": l.provider_expires_at,
                    "granted_scopes": l.granted_scopes,
                    "non_revocable_copy": l.non_revocable_copy,
                })
            })
            .collect();
        Ok(
            json!({"leases": rows, "total": total, "truncated": rows.len() < total && want.is_none()}),
        )
    }

    fn read_incident_report(&self, args: &Map<String, Value>) -> Result<Value, String> {
        no_extra(args, &[])?;
        let Message::IncidentReport { incidents } = self.ask(Message::IncidentReportRequest)?
        else {
            return Err("core sent an unexpected reply".into());
        };
        let total = incidents.len();
        let rows: Vec<Value> = incidents
            .iter()
            .take(self.cfg.max_rows)
            .map(|i| {
                // The keyed fingerprint is left out on purpose.
                json!({
                    "source": i.source,
                    "generation": i.generation,
                    "segment": i.segment,
                    "offset": i.offset,
                    "length": i.length,
                    "detector_version": i.detector_version,
                    "lease": i.lease.map(|l| hex(&l)),
                    "local_denied": i.local_denied,
                    "provider": provider_status(i.provider),
                    "time": i.time,
                })
            })
            .collect();
        Ok(json!({"incidents": rows, "total": total, "truncated": rows.len() < total}))
    }

    fn request_session(&self, args: &Map<String, Value>) -> Result<Value, String> {
        no_extra(
            args,
            &[
                "path",
                "tier",
                "assurance",
                "scopes",
                "destination",
                "local_lifetime_secs",
                "upstream_lifetime_secs",
                "job_deadline",
                "service_id",
                "incarnation_id",
                "digest",
            ],
        )?;
        let text = |k: &str, max: usize| -> Result<String, String> {
            match args.get(k) {
                Some(Value::String(s)) if !s.is_empty() && s.len() <= max => Ok(s.clone()),
                _ => Err(format!("{k} must be a string of 1 to {max} bytes")),
            }
        };
        let num = |k: &str, max: u64, required: bool| -> Result<Option<u64>, String> {
            match args.get(k) {
                None if !required => Ok(None),
                Some(Value::Number(n)) => n
                    .as_u64()
                    .filter(|v| *v <= max)
                    .map(Some)
                    .ok_or_else(|| format!("{k} is out of range")),
                _ => Err(format!("{k} must be a number")),
            }
        };
        let path = text("path", MAX_PATH_BYTES)?;
        let tier = num("tier", 2, true)?.unwrap_or(0) as u8;
        let assurance = num("assurance", 255, false)?.unwrap_or(1) as u8;
        let local = num("local_lifetime_secs", u32::MAX as u64, true)?.unwrap_or(0);
        let upstream = num("upstream_lifetime_secs", u32::MAX as u64, false)?;
        let deadline = num("job_deadline", u64::MAX, false)?;
        let destination = match args.get("destination") {
            None => None,
            Some(_) => Some(text("destination", MAX_SCOPE_BYTES)?),
        };
        let scopes = match args.get("scopes") {
            None => Vec::new(),
            Some(Value::Array(a)) if a.len() <= MAX_SCOPES => a
                .iter()
                .map(|s| match s {
                    Value::String(s) if !s.is_empty() && s.len() <= MAX_SCOPE_BYTES => {
                        Ok(s.clone())
                    }
                    _ => Err("a scope must be a string of 1 to 128 bytes".to_string()),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(format!("scopes must be an array of at most {MAX_SCOPES}")),
        };
        let id_arg = |k: &str| -> Result<[u8; 16], String> {
            match args.get(k) {
                Some(Value::String(s)) => unhex::<16>(k, s),
                _ => Err(format!("{k} must be 32 hex digits")),
            }
        };
        let digest = match args.get("digest") {
            Some(Value::String(s)) => unhex::<32>("digest", s)?,
            _ => return Err("digest must be 64 hex digits".into()),
        };
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| "no randomness".to_string())?;
        let reply = self.ask(Message::SessionPrepare {
            service_id: id_arg("service_id")?,
            incarnation_id: id_arg("incarnation_id")?,
            nonce,
            digest,
            job_deadline: deadline,
            path,
            tier,
            assurance,
            local_lifetime_secs: local,
            upstream_lifetime_secs: upstream,
            scopes,
            destination,
            // The CCSD proxy. File delivery is not offered here, and core
            // refuses it from this UID.
            delivery_mode: 0,
        })?;
        let Message::SessionPrepared { session_id } = reply else {
            return Err("core sent an unexpected reply".into());
        };
        Ok(json!({"session_id": hex(&session_id), "state": "prepared-inactive"}))
    }
}

fn no_extra(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    match args.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(_) => Err("an argument is not part of this tool".into()),
        None => Ok(()),
    }
}

fn error_reply(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
