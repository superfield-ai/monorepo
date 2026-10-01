//! Server-side TLS. The certificate chain and key come from PEM, and the protocol list is
//! `h2` then `http/1.1`. Plain text is never a fallback: a server built with TLS refuses
//! non-TLS clients.

use std::fmt;
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;

#[derive(Debug)]
pub enum TlsError {
    BadCertificate(String),
    BadKey(String),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::BadCertificate(m) => write!(f, "bad certificate: {m}"),
            TlsError::BadKey(m) => write!(f, "bad private key: {m}"),
        }
    }
}

impl std::error::Error for TlsError {}

#[derive(Clone)]
pub struct TlsConfig {
    pub(crate) config: Arc<ServerConfig>,
}

impl TlsConfig {
    pub fn from_pem(cert_chain_pem: &[u8], key_pem: &[u8]) -> Result<TlsConfig, TlsError> {
        let mut chain = Vec::new();
        for cert in CertificateDer::pem_slice_iter(cert_chain_pem) {
            chain.push(cert.map_err(|e| TlsError::BadCertificate(e.to_string()))?);
        }
        if chain.is_empty() {
            return Err(TlsError::BadCertificate(
                "no certificate found in the PEM".into(),
            ));
        }
        let key =
            PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| TlsError::BadKey(e.to_string()))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TlsError::BadCertificate(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|e| TlsError::BadKey(e.to_string()))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(TlsConfig {
            config: Arc::new(config),
        })
    }
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TlsConfig")
    }
}
