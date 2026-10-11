//! Control-plane budgets (`control-plane-budgets`,
//! `docs/code-reivew/20260917-134455-astra/01-authority-and-production-contract.md`
//! "Proposed budgets, subject to measurement").
//!
//! One struct, one config key per value, one named refusal type. The struct
//! lives in this crate because it is the lowest layer that enforces any of
//! them (delegation depth, rotation overlap, result retention, output event
//! size); `forge-flowd-proto-grpc` (message sizes, watchers, control
//! concurrency, deadline), `forge-flowd-client` (connect/TLS/deadline) and
//! `forge-flowd` (`control_plane:` in config.yaml, retention sweep) reach it
//! from here. Nothing in this file is a guarantee of latency: the p95 targets
//! are measured in `crates/flowd/src/control_plane.rs` and recorded in
//! `docs/technical/control-plane-budgets.md`.
//!
//! Per-attempt retained output (64 MiB) is deliberately *not* a field here:
//! it is the execution profile's `output_retained_bytes`
//! (`crates/flowd/src/profile_limits.rs`), and duplicating it would give one
//! limit two keys.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// The YAML block name every key below is reported under.
pub const CONFIG_BLOCK: &str = "control_plane";

/// `control_plane:` — every enforced control-plane limit, with the spec's
/// proposed defaults. Unknown keys are refused at load time so a typo cannot
/// silently leave a limit at its default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlPlaneBudgets {
    /// Overall deadline for one control RPC (server-side wrap of every
    /// control handler; client-side `grpc-timeout` on control calls).
    pub control_rpc_deadline_secs: u64,
    /// TCP connect budget inside the overall deadline (client
    /// `Endpoint::connect_timeout`).
    pub connect_timeout_secs: u64,
    /// TLS handshake budget inside the overall deadline (client wraps
    /// `Endpoint::connect` in `connect + tls_handshake`).
    pub tls_handshake_timeout_secs: u64,
    /// Largest accepted request body (checked by name in every handler;
    /// tonic's decoder limit is the backstop).
    pub max_request_body_bytes: u64,
    /// Largest accepted request metadata (sum of key + value bytes).
    pub max_metadata_bytes: u64,
    /// Largest single output/operation event payload appended to an
    /// operation record (`DurableStore::append_event`).
    pub max_output_event_bytes: u64,
    /// Concurrent `WatchOperation` streams one session may hold.
    pub max_watchers_per_session: u32,
    /// Deepest session a chain of `CreateChildSession` calls may reach
    /// (`DurableStore::create_child_session`).
    pub max_delegation_depth: u32,
    /// How long a completed result and its idempotency record are kept
    /// (`DurableStore::sweep_expired_results`).
    pub result_retention_secs: u64,
    /// Longest overlap a `RotateCredential` caller may request for the
    /// rotated-out credential.
    pub max_credential_overlap_secs: u64,
    /// How often an open watch re-checks its session is still authorized.
    /// Must be at most 1000 (the spec's "at most 1 s").
    pub watch_authz_recheck_millis: u64,
    /// Control RPC concurrency, reserved separately from execution slots
    /// (`FlowdService::control_semaphore`; see
    /// `docs/technical/control-plane-budgets.md` for where that separation
    /// is guaranteed).
    pub max_concurrent_control: u32,

    // --- the context service (`ctx-flowd-service`) ---------------------
    // Every `context_*` key is enforced by `forge_flowd::context_host` at
    // admission, before anything is made durable or acknowledged. They live in
    // this block, not a second one, so one enforced limit has one config owner;
    // a context request's *message* size is still `max_request_body_bytes`.
    /// Namespaces the host will hold open at once.
    pub context_max_namespaces: u32,
    /// Published records (object heads) one namespace may hold.
    pub context_max_records_per_namespace: u32,
    /// Largest single published record.
    pub context_max_record_bytes: u64,
    /// Largest single staged artifact (the sum of its chunks).
    pub context_max_artifact_bytes: u64,
    /// Artifacts one namespace may hold.
    pub context_max_artifacts_per_namespace: u32,
    /// Events one capture request may offer.
    pub context_max_events_per_capture: u32,
    /// Longest selector (source id, stream id, digest) a request may carry.
    pub context_max_selector_bytes: u32,
    /// Commits a namespace's history may reach; past it mutations are refused
    /// until retention (`ctx-retention-export`) runs.
    pub context_max_history_commits: u64,
    /// Largest exact evidence read; larger is refused, never truncated.
    pub context_max_evidence_read_bytes: u64,
    /// Capture requests in flight at once. A reservation of its own: reads and
    /// maintenance can neither starve it nor be starved by it.
    pub context_capture_concurrency: u32,
    /// Read requests in flight at once.
    pub context_read_concurrency: u32,
    /// Maintenance requests (status sweeps, pins) in flight at once.
    pub context_maintenance_concurrency: u32,
}

impl Default for ControlPlaneBudgets {
    fn default() -> Self {
        Self {
            control_rpc_deadline_secs: 5,
            connect_timeout_secs: 3,
            tls_handshake_timeout_secs: 3,
            max_request_body_bytes: MIB,
            max_metadata_bytes: 16 * KIB,
            max_output_event_bytes: 64 * KIB,
            max_watchers_per_session: 2,
            max_delegation_depth: 4,
            result_retention_secs: 7 * 86_400,
            max_credential_overlap_secs: 60,
            watch_authz_recheck_millis: 1_000,
            max_concurrent_control: 50,
            context_max_namespaces: 16,
            context_max_records_per_namespace: 10_000,
            context_max_record_bytes: MIB,
            context_max_artifact_bytes: 8 * MIB,
            context_max_artifacts_per_namespace: 1_024,
            context_max_events_per_capture: 100,
            context_max_selector_bytes: 256,
            context_max_history_commits: 100_000,
            context_max_evidence_read_bytes: MIB,
            context_capture_concurrency: 4,
            context_read_concurrency: 16,
            context_maintenance_concurrency: 1,
        }
    }
}

impl ControlPlaneBudgets {
    pub fn control_rpc_deadline(&self) -> Duration {
        Duration::from_secs(self.control_rpc_deadline_secs)
    }

    pub fn connect_timeout(&self) -> Duration {
        Duration::from_secs(self.connect_timeout_secs)
    }

    pub fn tls_handshake_timeout(&self) -> Duration {
        Duration::from_secs(self.tls_handshake_timeout_secs)
    }

    pub fn watch_authz_recheck(&self) -> Duration {
        Duration::from_millis(self.watch_authz_recheck_millis)
    }

    /// Refuse a block that cannot be enforced as written. Every message
    /// names the offending key.
    pub fn validate(&self) -> Result<(), String> {
        let nonzero: [(&str, u64); 23] = [
            ("control_rpc_deadline_secs", self.control_rpc_deadline_secs),
            ("connect_timeout_secs", self.connect_timeout_secs),
            (
                "tls_handshake_timeout_secs",
                self.tls_handshake_timeout_secs,
            ),
            ("max_request_body_bytes", self.max_request_body_bytes),
            ("max_metadata_bytes", self.max_metadata_bytes),
            ("max_output_event_bytes", self.max_output_event_bytes),
            (
                "max_watchers_per_session",
                u64::from(self.max_watchers_per_session),
            ),
            ("max_delegation_depth", u64::from(self.max_delegation_depth)),
            ("result_retention_secs", self.result_retention_secs),
            (
                "watch_authz_recheck_millis",
                self.watch_authz_recheck_millis,
            ),
            (
                "max_concurrent_control",
                u64::from(self.max_concurrent_control),
            ),
            (
                "context_max_namespaces",
                u64::from(self.context_max_namespaces),
            ),
            (
                "context_max_records_per_namespace",
                u64::from(self.context_max_records_per_namespace),
            ),
            ("context_max_record_bytes", self.context_max_record_bytes),
            (
                "context_max_artifact_bytes",
                self.context_max_artifact_bytes,
            ),
            (
                "context_max_artifacts_per_namespace",
                u64::from(self.context_max_artifacts_per_namespace),
            ),
            (
                "context_max_events_per_capture",
                u64::from(self.context_max_events_per_capture),
            ),
            (
                "context_max_selector_bytes",
                u64::from(self.context_max_selector_bytes),
            ),
            (
                "context_max_history_commits",
                self.context_max_history_commits,
            ),
            (
                "context_max_evidence_read_bytes",
                self.context_max_evidence_read_bytes,
            ),
            (
                "context_capture_concurrency",
                u64::from(self.context_capture_concurrency),
            ),
            (
                "context_read_concurrency",
                u64::from(self.context_read_concurrency),
            ),
            (
                "context_maintenance_concurrency",
                u64::from(self.context_maintenance_concurrency),
            ),
        ];
        for (key, value) in nonzero {
            if value == 0 {
                return Err(format!("{}: must be greater than 0", key_name(key)));
            }
        }
        for (key, value) in [
            ("connect_timeout_secs", self.connect_timeout_secs),
            (
                "tls_handshake_timeout_secs",
                self.tls_handshake_timeout_secs,
            ),
        ] {
            if value > self.control_rpc_deadline_secs {
                return Err(format!(
                    "{} ({}) must fit inside {} ({})",
                    key_name(key),
                    value,
                    key_name("control_rpc_deadline_secs"),
                    self.control_rpc_deadline_secs,
                ));
            }
        }
        if self.watch_authz_recheck_millis > 1_000 {
            return Err(format!(
                "{}: {} exceeds the 1000 ms ceiling (a watch must re-check authorization at least once per second)",
                key_name("watch_authz_recheck_millis"),
                self.watch_authz_recheck_millis
            ));
        }
        if self.max_output_event_bytes > self.max_request_body_bytes {
            return Err(format!(
                "{} ({}) cannot exceed {} ({})",
                key_name("max_output_event_bytes"),
                self.max_output_event_bytes,
                key_name("max_request_body_bytes"),
                self.max_request_body_bytes
            ));
        }
        if self.context_max_record_bytes > self.max_request_body_bytes {
            return Err(format!(
                "{} ({}) cannot exceed {} ({}): a record travels in one request",
                key_name("context_max_record_bytes"),
                self.context_max_record_bytes,
                key_name("max_request_body_bytes"),
                self.max_request_body_bytes
            ));
        }
        if self.context_max_evidence_read_bytes > self.max_request_body_bytes {
            return Err(format!(
                "{} ({}) cannot exceed {} ({}): an evidence read answers in one response",
                key_name("context_max_evidence_read_bytes"),
                self.context_max_evidence_read_bytes,
                key_name("max_request_body_bytes"),
                self.max_request_body_bytes
            ));
        }
        Ok(())
    }
}

/// `control_plane.<field>` — the one spelling every refusal uses.
pub fn key_name(field: &str) -> String {
    format!("{CONFIG_BLOCK}.{field}")
}

/// A named refusal: which key, what the limit is, what was observed.
/// `Display` always starts with the key, so a caller matching on the
/// message can find the limit that fired without parsing prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitExceeded {
    pub field: &'static str,
    pub limit: u64,
    pub observed: u64,
    pub unit: &'static str,
}

impl LimitExceeded {
    pub fn new(field: &'static str, limit: u64, observed: u64, unit: &'static str) -> Self {
        Self {
            field,
            limit,
            observed,
            unit,
        }
    }

    /// `control_plane.<field>`.
    pub fn key(&self) -> String {
        key_name(self.field)
    }
}

impl fmt::Display for LimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} exceeded: {} {} observed, limit is {} {}",
            self.key(),
            self.observed,
            self.unit,
            self.limit,
            self.unit
        )
    }
}

impl std::error::Error for LimitExceeded {}

/// Check `observed <= limit`, else the named refusal.
pub fn check(
    field: &'static str,
    limit: u64,
    observed: u64,
    unit: &'static str,
) -> Result<(), LimitExceeded> {
    if observed > limit {
        Err(LimitExceeded::new(field, limit, observed, unit))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let b = ControlPlaneBudgets::default();
        assert_eq!(b.control_rpc_deadline_secs, 5);
        assert_eq!(b.connect_timeout_secs, 3);
        assert_eq!(b.tls_handshake_timeout_secs, 3);
        assert_eq!(b.max_request_body_bytes, 1024 * 1024);
        assert_eq!(b.max_metadata_bytes, 16 * 1024);
        assert_eq!(b.max_output_event_bytes, 64 * 1024);
        assert_eq!(b.max_watchers_per_session, 2);
        assert_eq!(b.max_delegation_depth, 4);
        assert_eq!(b.result_retention_secs, 7 * 86_400);
        assert_eq!(b.max_credential_overlap_secs, 60);
        assert_eq!(b.watch_authz_recheck_millis, 1_000);
        assert_eq!(b.max_concurrent_control, 50);
        b.validate().unwrap();
    }

    #[test]
    fn refusal_names_the_key_first() {
        let err = check("max_watchers_per_session", 2, 3, "watchers").unwrap_err();
        assert!(err
            .to_string()
            .starts_with("control_plane.max_watchers_per_session"));
        assert!(check("max_watchers_per_session", 2, 2, "watchers").is_ok());
    }

    #[test]
    fn validate_refuses_budgets_that_cannot_nest() {
        let b = ControlPlaneBudgets {
            connect_timeout_secs: 6,
            control_rpc_deadline_secs: 5,
            ..Default::default()
        };
        let err = b.validate().unwrap_err();
        assert!(err.contains("control_plane.connect_timeout_secs"), "{err}");
        let b = ControlPlaneBudgets {
            watch_authz_recheck_millis: 1_500,
            ..Default::default()
        };
        let err = b.validate().unwrap_err();
        assert!(
            err.contains("control_plane.watch_authz_recheck_millis"),
            "{err}"
        );
        let b = ControlPlaneBudgets {
            max_delegation_depth: 0,
            ..Default::default()
        };
        assert!(b
            .validate()
            .unwrap_err()
            .contains("control_plane.max_delegation_depth"));
    }

    #[test]
    fn unknown_keys_are_refused_at_parse_time() {
        let err =
            serde_json::from_str::<ControlPlaneBudgets>(r#"{"max_watchers": 3}"#).unwrap_err();
        assert!(err.to_string().contains("max_watchers"));
    }

    #[test]
    fn context_defaults_validate_and_each_zero_is_refused_by_key() {
        let b = ControlPlaneBudgets::default();
        assert_eq!(b.context_max_namespaces, 16);
        assert_eq!(b.context_max_record_bytes, 1024 * 1024);
        assert_eq!(b.context_max_artifact_bytes, 8 * 1024 * 1024);
        assert_eq!(b.context_capture_concurrency, 4);
        assert_eq!(b.context_maintenance_concurrency, 1);
        b.validate().unwrap();
        for key in [
            "context_max_namespaces",
            "context_max_records_per_namespace",
            "context_max_record_bytes",
            "context_max_artifact_bytes",
            "context_max_artifacts_per_namespace",
            "context_max_events_per_capture",
            "context_max_selector_bytes",
            "context_max_history_commits",
            "context_max_evidence_read_bytes",
            "context_capture_concurrency",
            "context_read_concurrency",
            "context_maintenance_concurrency",
        ] {
            let mut json = serde_json::to_value(ControlPlaneBudgets::default()).unwrap();
            json[key] = serde_json::json!(0);
            let zeroed: ControlPlaneBudgets = serde_json::from_value(json).unwrap();
            let err = zeroed.validate().unwrap_err();
            assert!(
                err.contains(&format!("control_plane.{key}")),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn a_record_or_evidence_read_must_fit_one_message() {
        let b = ControlPlaneBudgets {
            context_max_record_bytes: 2 * 1024 * 1024,
            ..ControlPlaneBudgets::default()
        };
        let err = b.validate().unwrap_err();
        assert!(
            err.contains("control_plane.context_max_record_bytes"),
            "{err}"
        );
        let b = ControlPlaneBudgets {
            context_max_evidence_read_bytes: 2 * 1024 * 1024,
            ..ControlPlaneBudgets::default()
        };
        assert!(b
            .validate()
            .unwrap_err()
            .contains("control_plane.context_max_evidence_read_bytes"));
    }
}
