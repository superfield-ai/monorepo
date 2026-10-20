//! Trust for one private authority. The CLI reads `SF_CA_FILE`, and the acceptance tests read the authority the
//! deployed edge's certificate is signed by. The file is PEM, one or more `CERTIFICATE` blocks. The client then
//! trusts exactly those certificates in place of the public web roots, so a file that names one private authority
//! never trusts any other. Nothing here is consulted when the variable is unset.
//!
//! This file is compiled into the `sf` binary and into the Platform integration tests, which include it by path.

use std::path::Path;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};

/// The TLS client settings that trust exactly the certificates in the PEM file at `path`.
pub fn client_config(path: &Path) -> Result<Arc<ClientConfig>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the trusted authority {}: {e}", path.display()))?;
    let certificates = pem_certificates(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if certificates.is_empty() {
        return Err(format!(
            "{} holds no CERTIFICATE block, so it trusts nothing",
            path.display()
        ));
    }
    let mut roots = RootCertStore::empty();
    for der in certificates {
        roots
            .add(CertificateDer::from(der))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The DER bytes of every `CERTIFICATE` block in `text`. Any other block is ignored.
fn pem_certificates(text: &str) -> Result<Vec<Vec<u8>>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if line == BEGIN {
            body = Some(String::new());
        } else if line == END {
            let encoded = body
                .take()
                .ok_or("an END line with no BEGIN line before it")?;
            let der = STANDARD
                .decode(encoded)
                .map_err(|e| format!("a certificate is not base64: {e}"))?;
            out.push(der);
        } else if let Some(encoded) = body.as_mut() {
            encoded.push_str(line);
        }
    }
    if body.is_some() {
        return Err("a CERTIFICATE block has no END line".into());
    }
    Ok(out)
}
