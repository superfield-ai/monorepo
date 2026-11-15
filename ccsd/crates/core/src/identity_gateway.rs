//! The remote identity gate (ADR 0003, feature
//! `ccsd-m5-identity-gateway-failure-tests`). Evidence tier: advisory, "local
//! two-process", one UID.
//!
//! The identity gateway is NOT selected (ADR 0003 status block). Remote identity
//! is disabled unless a gateway and a trust policy are both configured, and the
//! daemon says so at start. This module holds that gate and the admission checks
//! the ADR 0003 Validation list names, run against a fixture SVID source behind
//! the [`SvidSource`] interface. No gateway process, no mTLS and no SPIFFE
//! Workload API client ships. Core still accepts only local Unix sockets.
//!
//! Admission order, each step refuses by a fixed code that holds no envelope
//! field, no key and no fingerprint:
//!
//! 1. Connection binding: the envelope must arrive on a gateway connection and
//!    name that connection's own id. A guard connection never carries one, and a
//!    gateway envelope replayed on another connection names the wrong id.
//! 2. The gateway identity of that connection must be on the trust list.
//! 3. The SVID source answers, or a still-valid cached answer stands in. The
//!    gateway's own identity must not be expired.
//! 4. The envelope's trust domain is permitted, matches its SPIFFE ID, has a
//!    bundle, is not expired, and the ID matches policy exactly.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde::Deserialize;

/// What an operator configures. Public data only.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// SPIFFE IDs of the gateway services core accepts envelopes from.
    #[serde(default)]
    pub gateways: BTreeSet<String>,
    /// Trust domains remote identities may come from.
    #[serde(default)]
    pub trust_domains: BTreeSet<String>,
    /// Exact SPIFFE IDs policy admits. No prefix or wildcard match.
    #[serde(default)]
    pub allowed_ids: BTreeSet<String>,
}

impl GatewayConfig {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("remote identity config: {e}"))
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("remote identity config {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    /// Why remote identity is disabled, or `None` when it is configured.
    pub fn disabled_reason(&self) -> Option<&'static str> {
        if self.gateways.is_empty() {
            Some("no gateway identity is configured")
        } else if self.trust_domains.is_empty() || self.allowed_ids.is_empty() {
            Some("no trust policy is configured")
        } else {
            None
        }
    }
}

/// The line the daemon prints at start. `cfg` is what loading the file gave, or
/// `None` when no file was named.
pub fn status_line(cfg: Option<&Result<GatewayConfig, String>>) -> String {
    match cfg {
        None => "remote identity: disabled, no gateway and no trust policy configured".into(),
        Some(Err(_)) => "remote identity: disabled, the config could not be read".into(),
        Some(Ok(c)) => match c.disabled_reason() {
            Some(why) => format!("remote identity: disabled, {why}"),
            None => "remote identity: configured, but no gateway process is shipped (gateway \
not selected, ADR 0003), so every remote request is still refused"
                .into(),
        },
    }
}

/// The gateway's own X.509-SVID and the trust bundles, as the Workload API
/// would stream them. The private key never leaves the source.
#[derive(Clone)]
pub struct SvidSnapshot {
    pub svid_id: String,
    pub not_after: u64,
    pub bundle_domains: BTreeSet<String>,
    #[allow(dead_code)]
    private_key: String,
}

impl SvidSnapshot {
    pub fn new(
        svid_id: String,
        not_after: u64,
        bundle_domains: BTreeSet<String>,
        private_key: String,
    ) -> Self {
        Self {
            svid_id,
            not_after,
            bundle_domains,
            private_key,
        }
    }
}

impl fmt::Debug for SvidSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SvidSnapshot")
            .field("svid_id", &self.svid_id)
            .field("not_after", &self.not_after)
            .field("private_key", &"<redacted>")
            .finish()
    }
}

/// The source has no connection to the Workload API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disconnected;

/// The Workload API seam. The real adapter is optional and not built.
pub trait SvidSource {
    /// The current identity and bundles, or `Err` when the source is
    /// disconnected.
    fn snapshot(&self) -> Result<SvidSnapshot, Disconnected>;
    /// Seconds since the epoch. The fixture owns its clock.
    fn now(&self) -> u64;
}

/// A fixture source read from a `key=value` file on every call, so a test
/// changes the world by rewriting the file. Keys: `now`, `connected`,
/// `svid_id`, `svid_not_after`, `bundles` (comma separated), `private_key`.
pub struct FileSvidSource {
    path: std::path::PathBuf,
}

impl FileSvidSource {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    fn read(&self) -> std::collections::BTreeMap<String, String> {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect()
    }
}

impl SvidSource for FileSvidSource {
    fn snapshot(&self) -> Result<SvidSnapshot, Disconnected> {
        let m = self.read();
        if m.get("connected").map(String::as_str) != Some("true") {
            return Err(Disconnected);
        }
        let num = |k: &str| m.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        Ok(SvidSnapshot::new(
            m.get("svid_id").cloned().unwrap_or_default(),
            num("svid_not_after"),
            m.get("bundles")
                .map(|b| {
                    b.split(',')
                        .filter(|d| !d.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            m.get("private_key").cloned().unwrap_or_default(),
        ))
    }

    fn now(&self) -> u64 {
        self.read()
            .get("now")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
}

/// The connection a request arrived on, as core's accept loop knows it.
#[derive(Debug, Clone)]
pub struct Conn {
    pub id: u64,
    /// `Some(gateway SPIFFE ID)` only on a socket reachable by that gateway
    /// alone. `None` on every guard connection.
    pub gateway: Option<String>,
}

/// The connection-bound identity envelope of ADR 0003.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub spiffe_id: String,
    pub trust_domain: String,
    pub fingerprint: String,
    pub not_after: u64,
    pub connection_id: u64,
    pub request_id: u64,
}

/// Why a remote identity was refused. The code holds no field of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Disabled,
    NotGatewayConnection,
    ConnectionMismatch,
    GatewayNotTrusted,
    SourceUnavailable,
    GatewayIdentityExpired,
    WrongTrustDomain,
    EnvelopeInconsistent,
    BundleUnavailable,
    IdentityExpired,
    PolicyMismatch,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::Disabled => "remote_identity_disabled",
            Refusal::NotGatewayConnection => "not_gateway_connection",
            Refusal::ConnectionMismatch => "connection_mismatch",
            Refusal::GatewayNotTrusted => "gateway_not_trusted",
            Refusal::SourceUnavailable => "source_unavailable",
            Refusal::GatewayIdentityExpired => "gateway_identity_expired",
            Refusal::WrongTrustDomain => "wrong_trust_domain",
            Refusal::EnvelopeInconsistent => "envelope_inconsistent",
            Refusal::BundleUnavailable => "trust_bundle_unavailable",
            Refusal::IdentityExpired => "identity_expired",
            Refusal::PolicyMismatch => "policy_mismatch",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// The admission checks over one SVID source.
pub struct Verifier<S: SvidSource> {
    source: S,
    cache: Option<SvidSnapshot>,
    /// Test-only: skip the connection binding and the trust-list check that
    /// hangs off it, for the defeat run of `tests/identity_gateway_process.rs`.
    #[cfg(feature = "test-defeat-gateway-binding")]
    pub defeat_binding: bool,
}

impl<S: SvidSource> Verifier<S> {
    pub fn new(source: S) -> Self {
        Self {
            source,
            cache: None,
            #[cfg(feature = "test-defeat-gateway-binding")]
            defeat_binding: false,
        }
    }

    pub fn now(&self) -> u64 {
        self.source.now()
    }

    pub fn admit(
        &mut self,
        cfg: &GatewayConfig,
        conn: &Conn,
        env: &Envelope,
    ) -> Result<(), Refusal> {
        let now = self.source.now();
        if cfg.disabled_reason().is_some() {
            return Err(Refusal::Disabled);
        }
        #[cfg(feature = "test-defeat-gateway-binding")]
        let bound_check = !self.defeat_binding;
        #[cfg(not(feature = "test-defeat-gateway-binding"))]
        let bound_check = true;
        if bound_check {
            if conn.gateway.is_none() {
                return Err(Refusal::NotGatewayConnection);
            }
            if env.connection_id != conn.id {
                return Err(Refusal::ConnectionMismatch);
            }
        }
        if let Some(g) = &conn.gateway {
            if !cfg.gateways.contains(g) {
                return Err(Refusal::GatewayNotTrusted);
            }
        }
        let snap = match self.source.snapshot() {
            Ok(s) => {
                self.cache = Some(s.clone());
                s
            }
            // A transient disconnect may use cached material until expiry.
            Err(Disconnected) => match &self.cache {
                Some(c) if c.not_after > now => c.clone(),
                _ => return Err(Refusal::SourceUnavailable),
            },
        };
        if snap.not_after <= now {
            return Err(Refusal::GatewayIdentityExpired);
        }
        if !cfg.trust_domains.contains(&env.trust_domain) {
            return Err(Refusal::WrongTrustDomain);
        }
        let prefix = format!("spiffe://{}/", env.trust_domain);
        if !env.spiffe_id.starts_with(&prefix) {
            return Err(Refusal::EnvelopeInconsistent);
        }
        if !snap.bundle_domains.contains(&env.trust_domain) {
            return Err(Refusal::BundleUnavailable);
        }
        if env.not_after <= now {
            return Err(Refusal::IdentityExpired);
        }
        if !cfg.allowed_ids.contains(&env.spiffe_id) {
            return Err(Refusal::PolicyMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            gateways: ["spiffe://t.example/gw".to_string()].into(),
            trust_domains: ["t.example".to_string()].into(),
            allowed_ids: ["spiffe://t.example/ci".to_string()].into(),
        }
    }

    #[test]
    fn missing_gateway_or_policy_is_disabled_and_named() {
        let mut c = cfg();
        assert!(c.disabled_reason().is_none());
        c.gateways.clear();
        assert!(status_line(Some(&Ok(c.clone()))).contains("no gateway"));
        let mut c = cfg();
        c.allowed_ids.clear();
        assert!(status_line(Some(&Ok(c))).contains("no trust policy"));
        assert!(status_line(None).contains("disabled"));
        assert!(status_line(Some(&Err("x".into()))).contains("could not be read"));
    }

    #[test]
    fn an_unknown_config_field_is_refused() {
        assert!(GatewayConfig::parse(r#"{"gatewayz":[]}"#).is_err());
    }

    #[test]
    fn the_snapshot_debug_redacts_the_key() {
        let s = SvidSnapshot::new("a".into(), 1, BTreeSet::new(), "SECRET-KEY".into());
        assert!(!format!("{s:?}").contains("SECRET-KEY"));
    }
}
