use sha2::{Digest, Sha256};

/// Who is on the other end, as proven by the mutual TLS handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// SHA-256 of the peer's end-entity certificate, lowercase hex. Authorization decisions
    /// compare this value, never a name the peer chose.
    pub fingerprint: String,
}

impl Peer {
    pub(crate) fn from_connection(conn: &quinn::Connection) -> Option<Peer> {
        let any = conn.peer_identity()?;
        let certs = any
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .ok()?;
        let leaf = certs.first()?;
        let digest = Sha256::digest(leaf.as_ref());
        Some(Peer {
            fingerprint: digest.iter().map(|b| format!("{b:02x}")).collect(),
        })
    }
}
