//! One static-key HTTP adapter the daemon registers for an HTTP broker UID
//! (feature `ccsd-m2-daemon-registers-static-key-http-adapter`, ADR 0008 and
//! ADR 0009).
//!
//! Core authorizes an HTTP proxy request only when `Config.brokers` names the
//! caller's UID and `Config.adapters` holds a valid [`AdapterSpec`] for that
//! broker's provider identity (`proxy_ops.rs`, `ProxyFault::NoAdapter`). The
//! `--http-adapter FILE` flag of `ccsd` is the one place the shipped binary
//! fills both. The adapter's `name` must equal the proxy's `--adapter`.
//!
//! **No credential is configured here.** The file has no field for one. The
//! credential is a vault entry of `provider`, released over `ReleaseToBroker`.

use ccsd_protocol::request::AdapterSpec;
use serde::Deserialize;

/// Longest provider identity, as `--pg-broker` accepts.
pub const MAX_PROVIDER_LEN: usize = 128;

/// One HTTP broker: its UID, the provider identity it serves and its adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpAdapter {
    pub broker_uid: u32,
    pub provider: String,
    pub spec: AdapterSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdapterFile {
    broker_uid: u32,
    provider: String,
    name: String,
    methods: Vec<String>,
    auth_header: String,
    #[serde(default)]
    auth_prefix: String,
    max_body: usize,
}

fn valid_provider(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PROVIDER_LEN
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Reads and checks one `--http-adapter` file. A JSON document with unknown
/// fields refused. `reserved` is the provider identity no broker may take.
pub fn http_adapter_from_file(file: &str, reserved: &str) -> Result<HttpAdapter, String> {
    let bad = |e: String| format!("--http-adapter {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let f: AdapterFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if f.broker_uid == 0 {
        return Err(bad("broker_uid 0: a broker UID is never root".into()));
    }
    if !valid_provider(&f.provider) {
        return Err(bad(format!(
            "invalid provider identity {:?} (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)",
            f.provider
        )));
    }
    if f.provider == reserved {
        return Err(bad(format!(
            "provider {reserved:?} is reserved for released static secrets"
        )));
    }
    let spec = AdapterSpec {
        name: f.name,
        methods: f.methods,
        auth_header: f.auth_header,
        auth_prefix: f.auth_prefix,
        extra_auth_fields: vec![],
        forbidden_headers: vec![],
        forbidden_query_params: vec![],
        max_body: f.max_body,
        allow_empty_segments: false,
        body_selector: None,
        operations: vec![],
    };
    if let Err(e) = spec.validate() {
        return Err(bad(format!(
            "invalid adapter spec: {e:?} (name {:?}, methods {:?}, auth_header {:?}, \
             auth_prefix {:?}, max_body {})",
            spec.name, spec.methods, spec.auth_header, spec.auth_prefix, spec.max_body
        )));
    }
    Ok(HttpAdapter {
        broker_uid: f.broker_uid,
        provider: f.provider,
        spec,
    })
}
