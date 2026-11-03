//! The `NativeAgentHost` adapter for fastenv's version 1 wire (`ctl-native-agent-host-wire`, `docs/architecture.md`,
//! "The native agent sandbox").
//!
//! [`crate::native_agent::NativeAgentHost`] is ctl's provider interface for a native agent turn: the declaration of
//! the vendor relay endpoint, the job's output, the job's removal and its descendant inventory. This file implements
//! it for [`WireHost`], over the same unix socket, frames and envelope the job adapter uses. ctl links neither
//! fastenv nor melt-runtime (`scripts/product-deps.toml`). The server side is `crates/fastenv/src/agent_wire.rs` in
//! the monorepo, specified in `crates/fastenv/docs/service-seam.md`, "The native agent host frames, as implemented".
//!
//! The frames and the rule each keeps:
//!
//! - `endpoint` is the query `agent_endpoint` with `{protocol, query, name, token}` and no scope. The answer must
//!   name the endpoint that was asked about, with its class and the hosts it carries. A name the server does not
//!   declare is refused, never defaulted.
//! - `output` is the query `agent_output` with `{protocol, query, scope, token}`. The answer must name the scope
//!   that was asked about and carry the output as hex with its length and `sha256`. Bytes that do not match either
//!   are refused as `output-digest-mismatch`, never returned. The server refuses output that is over the bound,
//!   that has a recorded gap or whose stream has not ended, and each of those is an error here, so it is not a
//!   reply. No output at all is `None`.
//! - `remove` is the existing `remove` mutation against the exact incarnation `observe` names. A job that is
//!   absent has nothing to remove.
//! - `descendants` is the query `agent_inventory`. The answer must name the scope that was asked about, say it is
//!   complete and list pids. A missing list, a pid that is not a `u32` and an answer for another scope each observe
//!   nothing: the error is `Unknown`, and an inventory that was not observed is never an empty one.
//!
//! A server that does not list a frame in its operations makes the native agent host unsupported, naming the frame.
//! [`agent_host_support`] is that check, and [`crate::native_agent::agent_readiness`] uses it.
//!
//! The adapter is exercised in `native_agent_wire_tests.rs` against a server double that speaks the documented frames
//! over a real unix socket. It has not been run against the real fastenv server in one process, because that needs
//! ctl to link fastenv.

use crate::native_agent::{EndpointDecl, NativeAgentHost};
use crate::native_ci::{HostError, HostPhase, NativeCiHost};
use crate::native_wire::{
    Probe, UnixLines, WireCapabilities, WireHost, WireIo, WireScope, WIRE_VERSION,
};
use serde_json::{json, Value};

/// This crate contains the agent host adapter. Reported first, so the missing piece is never silent.
pub const AGENT_ADAPTER_PRESENT: bool = true;
/// The queries a server must list for a native agent host.
pub const REQUIRED_AGENT_OPERATIONS: [&str; 3] =
    ["agent_endpoint", "agent_output", "agent_inventory"];

/// `Ok` when the server lists every frame the agent host needs. `Err` names the first one it does not.
pub fn agent_host_support(caps: &WireCapabilities) -> Result<(), String> {
    if !AGENT_ADAPTER_PRESENT {
        return Err("the NativeAgentHost wire adapter".into());
    }
    for op in REQUIRED_AGENT_OPERATIONS {
        if !caps.lists(op) {
            return Err(format!("server operation `{op}`"));
        }
    }
    Ok(())
}

/// Connect a host for a native agent turn. The probe must have passed [`crate::native_agent::agent_readiness`].
pub fn connect_agent_host(
    probe: &Probe,
    scope: WireScope,
) -> Result<WireHost<UnixLines>, HostError> {
    let features =
        crate::native_wire::launcher_features(&probe.launcher).map_err(HostError::Unavailable)?;
    let token = probe
        .token
        .as_deref()
        .ok_or_else(|| HostError::Unavailable("no grant token".into()))?;
    let io =
        UnixLines::connect(&probe.socket).map_err(|e| HostError::Unavailable(e.to_string()))?;
    WireHost::connect(io, token, features, scope)
}

fn malformed(frame: &str, what: &str) -> HostError {
    HostError::Unknown(format!("{frame}: the answer {what}"))
}

impl<T: WireIo> WireHost<T> {
    /// One agent query. `Ok(None)` is the server's `not_found`. Anything else that is not a result is an error
    /// carrying the server's refusal by name.
    fn agent_query(&self, query: &str, mut frame: Value) -> Result<Option<Value>, HostError> {
        if !self.wire_capabilities().lists(query) {
            return Err(HostError::Unsupported {
                field: query.into(),
                reason: format!("the server does not serve {query}"),
            });
        }
        frame["protocol"] = json!(WIRE_VERSION);
        frame["query"] = json!(query);
        let reply = self.call(frame)?;
        let bound = self.wire_capabilities().max_frame_bytes;
        let size = reply.to_string().len();
        if size > bound {
            return Err(HostError::Unsupported {
                field: "frame".into(),
                reason: format!("the {query} answer is {size} bytes, over the {bound} frame bound"),
            });
        }
        if reply.get("ok") == Some(&Value::Bool(true)) {
            return Ok(Some(reply.get("result").cloned().unwrap_or(Value::Null)));
        }
        if reply.pointer("/error/kind").and_then(Value::as_str) == Some("not_found") {
            return Ok(None);
        }
        Err(crate::native_wire::error_of(&reply))
    }

    fn agent_scoped(&self, query: &str, id: &str) -> Result<Option<Value>, HostError> {
        let scope = self.scope_value(id);
        let Some(result) = self.agent_query(query, json!({ "scope": scope }))? else {
            return Ok(None);
        };
        // An answer about another scope observed nothing about this one.
        if result.get("scope") != Some(&scope) {
            return Err(malformed(
                query,
                "does not name the scope that was asked about",
            ));
        }
        Ok(Some(result))
    }
}

impl<T: WireIo> NativeAgentHost for WireHost<T> {
    fn endpoint(&self, name: &str) -> Result<EndpointDecl, HostError> {
        let Some(r) = self.agent_query("agent_endpoint", json!({ "name": name }))? else {
            return Err(HostError::Unsupported {
                field: "endpoint".into(),
                reason: format!("the server declares no endpoint {name:?}"),
            });
        };
        if r.get("name").and_then(Value::as_str) != Some(name) {
            return Err(malformed(
                "agent_endpoint",
                "does not name the endpoint that was asked about",
            ));
        }
        let class = r
            .get("class")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("agent_endpoint", "names no class"))?;
        let hosts: Option<Vec<String>> = r.get("hosts").and_then(Value::as_array).and_then(|a| {
            a.iter()
                .map(|h| h.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        });
        let hosts = hosts.ok_or_else(|| malformed("agent_endpoint", "lists no hosts"))?;
        Ok(EndpointDecl {
            class: class.into(),
            hosts,
        })
    }

    fn output(&self, id: &str) -> Result<Option<Vec<u8>>, HostError> {
        let Some(r) = self.agent_scoped("agent_output", id)? else {
            return Ok(None);
        };
        let hex = r
            .get("output_hex")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("agent_output", "carries no output_hex"))?;
        let len = r
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| malformed("agent_output", "names no length"))?;
        let want = r
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("agent_output", "names no digest"))?;
        let bytes = if hex.is_empty() {
            Vec::new()
        } else {
            crate::native_ci::unhex(hex)
                .ok_or_else(|| malformed("agent_output", "carries output that is not hex"))?
        };
        let got = format!(
            "sha256:{}",
            crate::native_ci::hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref())
        );
        if bytes.len() as u64 != len || got != want {
            return Err(HostError::Unsupported {
                field: "output-digest-mismatch".into(),
                reason: "the output does not match its length and sha256, so it is not a reply"
                    .into(),
            });
        }
        Ok(Some(bytes))
    }

    fn remove(&self, id: &str) -> Result<(), HostError> {
        if !self.wire_capabilities().lists("remove") {
            return Err(HostError::Unsupported {
                field: "operations".into(),
                reason: "the server does not serve remove".into(),
            });
        }
        let seen = self.observe(id)?;
        if seen.phase == HostPhase::Absent {
            return Ok(());
        }
        let Some(incarnation) = seen.incarnation else {
            return Err(HostError::Unknown(
                "remove: the job has no incarnation to name".into(),
            ));
        };
        self.submit_remove(id, &incarnation)
    }

    fn descendants(&self, id: &str) -> Result<Vec<u32>, HostError> {
        let Some(r) = self.agent_scoped("agent_inventory", id)? else {
            return Err(HostError::Unknown(
                "agent_inventory: the server has no such scope, so nothing was observed".into(),
            ));
        };
        if r.get("complete") != Some(&Value::Bool(true)) {
            return Err(malformed("agent_inventory", "does not say it is complete"));
        }
        let list = r
            .get("descendants")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("agent_inventory", "lists no descendants"))?;
        list.iter()
            .map(|p| p.as_u64().and_then(|n| u32::try_from(n).ok()))
            .collect::<Option<Vec<u32>>>()
            .ok_or_else(|| malformed("agent_inventory", "lists a pid that is not a u32"))
    }
}

#[cfg(test)]
#[path = "native_agent_wire_tests.rs"]
mod native_agent_wire_tests;
