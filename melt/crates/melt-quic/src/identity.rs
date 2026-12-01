use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::RootCertStore;

use crate::{Error, Result};

/// This service's certificate chain and private key.
pub struct Identity {
    pub(crate) chain: Vec<CertificateDer<'static>>,
    pub(crate) key: PrivateKeyDer<'static>,
}

impl Identity {
    pub fn from_pem(cert_chain_pem: &[u8], key_pem: &[u8]) -> Result<Identity> {
        let mut chain = Vec::new();
        for c in CertificateDer::pem_slice_iter(cert_chain_pem) {
            chain.push(c.map_err(|e| Error::Config(format!("certificate: {e}")))?);
        }
        if chain.is_empty() {
            return Err(Error::Config("no certificate found in the PEM".into()));
        }
        let key = PrivateKeyDer::from_pem_slice(key_pem)
            .map_err(|e| Error::Config(format!("private key: {e}")))?;
        Ok(Identity { chain, key })
    }

    /// Whether `key_pem` holds a PEM private key a handshake can be signed with, such as a key a credential manager
    /// released. The error holds no byte of it: the PEM parser's own error can quote a line of the key.
    pub fn check_private_key(key_pem: &[u8]) -> Result<()> {
        PrivateKeyDer::from_pem_slice(key_pem)
            .ok()
            .and_then(|key| provider().key_provider.load_private_key(key).ok())
            .map(drop)
            .ok_or_else(|| Error::Config("private key: not a usable PEM private key".into()))
    }

    /// SHA-256 of the leaf certificate in this chain, lowercase hex, matching [`crate::Peer::fingerprint`].
    pub fn fingerprint(&self) -> String {
        crate::peer::fingerprint_der(self.chain[0].as_ref())
    }

    pub(crate) fn clone_parts(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (self.chain.clone(), self.key.clone_key())
    }
}

/// The one authority whose certificates are accepted from peers. There are no system roots.
#[derive(Clone)]
pub struct Trust {
    pub(crate) roots: Arc<RootCertStore>,
}

impl Trust {
    pub fn from_ca_pem(ca_pem: &[u8]) -> Result<Trust> {
        let mut roots = RootCertStore::empty();
        let mut count = 0;
        for c in CertificateDer::pem_slice_iter(ca_pem) {
            let c = c.map_err(|e| Error::Config(format!("authority: {e}")))?;
            roots
                .add(c)
                .map_err(|e| Error::Config(format!("authority: {e}")))?;
            count += 1;
        }
        if count == 0 {
            return Err(Error::Config("no certificate found in the PEM".into()));
        }
        Ok(Trust {
            roots: Arc::new(roots),
        })
    }
}

pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}
