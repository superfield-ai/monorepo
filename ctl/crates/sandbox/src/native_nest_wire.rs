//! The `NestHost` adapter for fastenv's version 1 wire (`ctl-native-nested-real-run`,
//! `docs/technical/ci-sandbox-backends.md`, "The nested wire adapter").
//!
//! [`crate::native_nested::NestHost`] is ctl's provider interface for recursive child scopes. This file implements it
//! for [`WireHost`], so the nested controller talks to a fastenv server over the same unix socket, frames and
//! envelope the job adapter uses. ctl links neither fastenv nor melt-runtime (`scripts/product-deps.toml`).
//!
//! The version 1 server serves `create`, `prepare`, `activate`, `stop` and `remove` as lifecycle mutations. Since
//! `fastenv-wire-nesting-frames` it also serves the frames below when it is configured with a nesting service, and
//! lists exactly those it serves in its operations (`crates/fastenv/docs/service-seam.md`, "The nesting frames of
//! the version 1 wire, as implemented"). ctl links no fastenv code, so this adapter is exercised here against a
//! fixture server and there against the real one with the same literal frames. A server that does not list them
//! makes the nested path unsupported, naming the missing piece. Nothing here is ever labelled protected.
//!
//! The mapping:
//!
//! - `prepare` is the mutation `nest_prepare` (parent, scope, the approval's wire form, the command). The server's
//!   spawner runs its own `confine` against the policy it pinned. A refusal arrives as an error whose refusal
//!   `field` is the stable [`NestRefusal::code`].
//! - `activate` is `nest_activate`, `cancel_prepared` is `nest_cancel`, `stop` is `nest_stop`, `narrow` is
//!   `nest_narrow` (and needs the launcher feature `nest-narrow`).
//! - `inventory` is the query `nest_inventory`. The answer must name the scope that was asked about, else nothing
//!   was observed. `ready` is the query `nest_ready`.
//!
//! Request ids derive from the scope id and the purpose, so a restarted supervisor sends the same ids and the server
//! answers from its record. `stop` is the exception: it is idempotent by nature and a retry must reach the server, so
//! its id carries a nonce.

use crate::native_ci::{HostError, NestedSupport};
use crate::native_nested::{Approval, Inventory, NestHost, NestRefusal, ParentPolicy};
use crate::native_wire::{
    derived_uuid, label, readiness, Probe, Ready, WireCapabilities, WireHost, WireIo,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

/// This crate contains the nested adapter. Reported first, so the missing piece is never silent.
pub const NEST_ADAPTER_PRESENT: bool = true;
/// The launcher feature every nested scope needs (the spawner and the scope tree).
pub const REQUIRED_NEST_LAUNCHER_FEATURES: [&str; 1] = ["nest-scope"];
/// The launcher feature in-place narrowing needs. Without it a tightening ends the scopes it cannot narrow.
pub const NARROW_LAUNCHER_FEATURE: &str = "nest-narrow";
/// Operations a server must list for the nested path: mutations first, then the two queries.
pub const REQUIRED_NEST_OPERATIONS: [&str; 6] = [
    "nest_prepare",
    "nest_activate",
    "nest_cancel",
    "nest_stop",
    "nest_inventory",
    "nest_ready",
];
/// Listed only by a server that can narrow a pinned policy in place.
pub const NARROW_OPERATION: &str = "nest_narrow";

/// Whether the adapter, the launcher and the server together prove nested scopes. `Missing` names the first
/// piece that is not there.
pub fn nested_support(caps: &WireCapabilities, launcher_features: &[String]) -> NestedSupport {
    if !NEST_ADAPTER_PRESENT {
        return NestedSupport::Missing("the NestHost wire adapter".into());
    }
    for need in REQUIRED_NEST_LAUNCHER_FEATURES {
        if !launcher_features.iter().any(|f| f == need) {
            return NestedSupport::Missing(format!(
                "launcher feature `{need}` (the installed launcher lists: {}); reinstall fastenv-ns",
                launcher_features.join(" ")
            ));
        }
    }
    for op in REQUIRED_NEST_OPERATIONS {
        if !caps.lists(op) {
            return NestedSupport::Missing(format!("server operation `{op}`"));
        }
    }
    NestedSupport::Supported
}

/// `readiness` plus the nested pieces. `Ok` only when a native job could run and nested scopes are proven.
pub fn nested_readiness(probe: &Probe) -> Result<Ready, String> {
    let ready = readiness(probe)?;
    match nested_support(&ready.capabilities, &ready.launcher_features) {
        NestedSupport::Supported => Ok(ready),
        NestedSupport::Missing(piece) => Err(format!("missing piece: {piece}")),
    }
}

/// The decision `ci-exec` makes for a job that asks for `nested_containers` on the native backend.
/// `Ok` when nested scopes are proven. `Err` names the missing piece, and nothing falls back to docker or the host.
pub fn nested_decision(probe: &Probe) -> Result<(), String> {
    nested_readiness(probe).map(|_| ())
}

/// A service id on the wire: at most 64 of `[A-Za-z0-9_-]`, unique per scope id. A scope id holds `/`, so the
/// readable part is sanitised and a digest of the full id keeps two scopes from sharing a label.
pub fn scope_label(scope: &str) -> String {
    let hash = crate::native_ci::sha256_hex(&["native-nest-scope", scope]);
    let readable: String = label(scope).chars().take(40).collect();
    format!("{readable}-{}", &hash[..16])
}

static STOP_NONCE: AtomicU64 = AtomicU64::new(0);

fn provider(e: HostError) -> NestRefusal {
    match e {
        HostError::Unsupported { field, reason } => NestRefusal::Unsupported { field, reason },
        HostError::Unknown(m) | HostError::Unavailable(m) | HostError::Failed(m) => {
            NestRefusal::Provider(m)
        }
    }
}

/// Map a spawner refusal, which carries a stable code in the refusal `field`, back to the typed refusal.
fn spawner_refusal(e: HostError, approval: &Approval) -> NestRefusal {
    let HostError::Unsupported { field, reason } = &e else {
        return provider(e);
    };
    match field.as_str() {
        "wrong-parent" => NestRefusal::WrongParent,
        "depth-exceeded" => NestRefusal::DepthExceeded,
        "widens" => NestRefusal::Widens {
            what: reason.clone(),
        },
        "outside-grant" => NestRefusal::OutsideGrant {
            path: reason.into(),
        },
        "not-delegable" => NestRefusal::NotDelegable {
            grant: reason.clone(),
        },
        "access-widening" => NestRefusal::AccessWidening {
            grant: reason.clone(),
        },
        "stale-policy" => NestRefusal::StalePolicy {
            approved: approval.policy_version,
            pinned: reason
                .strip_prefix("pinned=")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
        },
        _ => provider(e),
    }
}

impl<T: WireIo> WireHost<T> {
    fn nest_scope_value(&self, scope: &str) -> Value {
        json!({ "deployment_id": self.deployment_id(), "service_id": scope_label(scope) })
    }

    fn nest_submit(&self, scope: &str, purpose: &str, body: Value) -> Result<Value, HostError> {
        let key = format!("nest:{scope}");
        self.submit_at(&key, self.nest_scope_value(scope), purpose, None, body)
    }

    fn nest_requires(&self, op: &str) -> Result<(), NestRefusal> {
        if self.wire_capabilities().lists(op) {
            Ok(())
        } else {
            Err(NestRefusal::Unsupported {
                field: op.into(),
                reason: format!("the server does not serve {op}"),
            })
        }
    }

    fn nest_query(&self, query: &str, scope: &str) -> Result<Value, NestRefusal> {
        self.nest_requires(&format!("nest_{query}"))?;
        let reply = self
            .call(json!({
                "protocol": crate::native_wire::WIRE_VERSION,
                "query": format!("nest_{query}"),
                "scope": self.nest_scope_value(scope),
                "name": scope,
            }))
            .map_err(provider)?;
        if reply.get("ok") != Some(&Value::Bool(true)) {
            return Err(NestRefusal::Provider(format!(
                "nest_{query} was refused: {}",
                reply
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            )));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}

fn pids(v: &Value, key: &str) -> Option<Vec<u32>> {
    v.get(key)?
        .as_array()?
        .iter()
        .map(|p| p.as_u64().map(|n| n as u32))
        .collect()
}

impl<T: WireIo> NestHost for WireHost<T> {
    fn prepare(
        &self,
        scope: &str,
        parent: &str,
        approval: &Approval,
        command: &[String],
    ) -> Result<(), NestRefusal> {
        self.nest_requires("nest_prepare")?;
        self.nest_submit(
            scope,
            "nest-prepare",
            json!({
                "op": "nest_prepare", "scope": scope, "parent": parent,
                "approval": approval.to_wire(), "command": command, "cwd": "/",
            }),
        )
        .map(|_| ())
        .map_err(|e| spawner_refusal(e, approval))
    }

    fn activate(&self, scope: &str) -> Result<(), NestRefusal> {
        self.nest_requires("nest_activate")?;
        self.nest_submit(
            scope,
            "nest-activate",
            json!({"op": "nest_activate", "scope": scope}),
        )
        .map(|_| ())
        .map_err(provider)
    }

    fn cancel_prepared(&self, scope: &str) -> Result<(), NestRefusal> {
        self.nest_requires("nest_cancel")?;
        self.nest_submit(
            scope,
            "nest-cancel",
            json!({"op": "nest_cancel", "scope": scope}),
        )
        .map(|_| ())
        .map_err(provider)
    }

    fn stop(&self, scope: &str) -> Result<(), NestRefusal> {
        self.nest_requires("nest_stop")?;
        let nonce = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            STOP_NONCE.fetch_add(1, Ordering::SeqCst)
        );
        self.nest_submit(
            scope,
            &format!("nest-stop-{nonce}"),
            json!({"op": "nest_stop", "scope": scope}),
        )
        .map(|_| ())
        .map_err(provider)
    }

    fn inventory(&self, scope: &str) -> Result<Inventory, NestRefusal> {
        let r = self.nest_query("inventory", scope)?;
        // An answer about another scope, or one that does not list both views, observed nothing.
        if r.get("scope").and_then(Value::as_str) != Some(scope) {
            return Err(NestRefusal::Provider(
                "the inventory does not answer the scope that was asked about".into(),
            ));
        }
        match (pids(&r, "immediate"), pids(&r, "descendants")) {
            (Some(immediate), Some(descendants)) => Ok(Inventory {
                immediate,
                descendants,
            }),
            _ => Err(NestRefusal::Provider(
                "the inventory lists no recursive view".into(),
            )),
        }
    }

    fn narrow(&self, scope: &str, policy: &ParentPolicy) -> Result<(), NestRefusal> {
        if !self
            .launcher_features()
            .iter()
            .any(|f| f == NARROW_LAUNCHER_FEATURE)
        {
            return Err(NestRefusal::Unsupported {
                field: NARROW_LAUNCHER_FEATURE.into(),
                reason: format!(
                    "the installed launcher lists: {}; not run: reinstall fastenv-ns with `{NARROW_LAUNCHER_FEATURE}`",
                    self.launcher_features().join(" ")
                ),
            });
        }
        self.nest_requires(NARROW_OPERATION)?;
        self.nest_submit(
            scope,
            &format!("nest-narrow-v{}", policy.version),
            json!({"op": NARROW_OPERATION, "scope": scope, "policy": policy.to_wire()}),
        )
        .map(|_| ())
        .map_err(provider)
    }

    fn ready(&self, scope: &str) -> bool {
        self.nest_query("ready", scope)
            .ok()
            .and_then(|r| r.get("ready").and_then(Value::as_bool))
            .unwrap_or(false)
    }
}

/// A deterministic id for tests and logs that want the derived request id of a nested purpose.
pub fn request_id(scope: &str, purpose: &str) -> String {
    derived_uuid(&["native-ci-request", &format!("nest:{scope}"), purpose])
}

#[cfg(test)]
#[path = "native_nest_wire_tests.rs"]
mod native_nest_wire_tests;
