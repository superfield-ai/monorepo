//! OpenSSH user certificates, private key files and key revocation lists
//! (ADR 0016). Pure byte formats over `ring` Ed25519. No process is run here.
//!
//! The formats are PROTOCOL.certkeys (`ssh-ed25519-cert-v01@openssh.com`),
//! the `openssh-key-v1` private key container and PROTOCOL.krl. The tests of
//! this crate check each one against the real `ssh-keygen` and `sshd`.

use std::collections::BTreeSet;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair};
use zeroize::Zeroizing;

pub const KEY_TYPE: &str = "ssh-ed25519";
pub const CERT_TYPE: &str = "ssh-ed25519-cert-v01@openssh.com";
const CERT_USER: u32 = 1;

/// Signs for a CA. The private key stays behind this seam.
pub trait CaSigner: Send + Sync {
    /// The CA public key as an SSH wire blob (`string "ssh-ed25519", string pk`).
    fn public_blob(&self) -> Vec<u8>;
    /// A raw 64-byte Ed25519 signature, or none.
    fn sign(&self, data: &[u8]) -> Option<Vec<u8>>;
}

/// A CA backed by a `ring` Ed25519 key. The fixture and the in-process signer.
pub struct RingCa(Ed25519KeyPair);

impl RingCa {
    pub fn from_seed(seed: &[u8; 32]) -> Option<Self> {
        Ed25519KeyPair::from_seed_unchecked(seed).ok().map(Self)
    }

    /// `ssh-ed25519 <base64>`, the form `TrustedUserCAKeys` reads.
    pub fn authorized_line(&self) -> String {
        format!("{KEY_TYPE} {}", STANDARD.encode(self.public_blob()))
    }
}

impl CaSigner for RingCa {
    fn public_blob(&self) -> Vec<u8> {
        public_blob(self.0.public_key().as_ref())
    }

    fn sign(&self, data: &[u8]) -> Option<Vec<u8>> {
        Some(self.0.sign(data).as_ref().to_vec())
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s);
}

/// `string "ssh-ed25519", string pk`.
pub fn public_blob(pk: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, KEY_TYPE.as_bytes());
    put_str(&mut b, pk);
    b
}

/// What the certificate grants. Nothing outside this struct is signed.
pub struct CertSpec<'a> {
    pub user_pk: &'a [u8; 32],
    pub serial: u64,
    pub key_id: &'a str,
    pub principal: &'a str,
    pub valid_after: u64,
    pub valid_before: u64,
    pub source_address: Option<&'a str>,
    pub permit_pty: bool,
}

/// The signed certificate blob. Agent, port, X11 and `user-rc` extensions are
/// never written.
pub fn build_cert(spec: &CertSpec<'_>, ca: &dyn CaSigner) -> Option<Vec<u8>> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).ok()?;
    let mut c = Vec::new();
    put_str(&mut c, CERT_TYPE.as_bytes());
    put_str(&mut c, &nonce);
    put_str(&mut c, spec.user_pk);
    put_u64(&mut c, spec.serial);
    put_u32(&mut c, CERT_USER);
    put_str(&mut c, spec.key_id.as_bytes());
    let mut principals = Vec::new();
    put_str(&mut principals, spec.principal.as_bytes());
    put_str(&mut c, &principals);
    put_u64(&mut c, spec.valid_after);
    put_u64(&mut c, spec.valid_before);
    let mut critical = Vec::new();
    if let Some(addr) = spec.source_address {
        put_str(&mut critical, b"source-address");
        let mut data = Vec::new();
        put_str(&mut data, addr.as_bytes());
        put_str(&mut critical, &data);
    }
    put_str(&mut c, &critical);
    let mut ext = Vec::new();
    if spec.permit_pty {
        put_str(&mut ext, b"permit-pty");
        put_str(&mut ext, b"");
    }
    put_str(&mut c, &ext);
    put_str(&mut c, b"");
    put_str(&mut c, &ca.public_blob());
    let sig = ca.sign(&c)?;
    let mut sig_blob = Vec::new();
    put_str(&mut sig_blob, KEY_TYPE.as_bytes());
    put_str(&mut sig_blob, &sig);
    put_str(&mut c, &sig_blob);
    Some(c)
}

/// `ssh-ed25519-cert-v01@openssh.com <base64> <comment>`.
pub fn cert_line(blob: &[u8], comment: &str) -> String {
    format!("{CERT_TYPE} {} {comment}", STANDARD.encode(blob))
}

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

/// The fields of a certificate this adapter signed, read back from its bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedCert {
    pub user_pk: Vec<u8>,
    pub serial: u64,
    pub key_id: String,
    pub principals: Vec<String>,
    pub valid_after: u64,
    pub valid_before: u64,
    pub critical_names: Vec<String>,
    pub extension_names: Vec<String>,
    pub ca_blob: Vec<u8>,
}

fn names(packed: &[u8]) -> Option<Vec<String>> {
    let mut r = Rd(packed);
    let mut out = Vec::new();
    while !r.0.is_empty() {
        out.push(String::from_utf8(r.string()?.to_vec()).ok()?);
        r.string()?;
    }
    Some(out)
}

/// Parses a certificate blob and checks its CA signature with `ring`.
pub fn parse_cert(blob: &[u8]) -> Option<ParsedCert> {
    let mut r = Rd(blob);
    if r.string()? != CERT_TYPE.as_bytes() {
        return None;
    }
    r.string()?;
    let user_pk = r.string()?.to_vec();
    let serial = r.u64()?;
    if r.u32()? != CERT_USER {
        return None;
    }
    let key_id = String::from_utf8(r.string()?.to_vec()).ok()?;
    let mut pr = Rd(r.string()?);
    let mut principals = Vec::new();
    while !pr.0.is_empty() {
        principals.push(String::from_utf8(pr.string()?.to_vec()).ok()?);
    }
    let valid_after = r.u64()?;
    let valid_before = r.u64()?;
    let critical_names = names(r.string()?)?;
    let extension_names = names(r.string()?)?;
    r.string()?;
    let ca_blob = r.string()?.to_vec();
    let signed_len = blob.len() - r.0.len();
    let sig_blob = r.string()?;
    if !r.0.is_empty() {
        return None;
    }
    let mut sr = Rd(sig_blob);
    if sr.string()? != KEY_TYPE.as_bytes() {
        return None;
    }
    let sig = sr.string()?;
    let mut cr = Rd(&ca_blob);
    if cr.string()? != KEY_TYPE.as_bytes() {
        return None;
    }
    let ca_pk = cr.string()?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, ca_pk)
        .verify(&blob[..signed_len], sig)
        .ok()?;
    Some(ParsedCert {
        user_pk,
        serial,
        key_id,
        principals,
        valid_after,
        valid_before,
        critical_names,
        extension_names,
        ca_blob,
    })
}

/// An unencrypted `openssh-key-v1` Ed25519 private key file.
pub fn openssh_private_key(seed: &[u8; 32], pk: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut check = [0u8; 4];
    let _ = getrandom::fill(&mut check);
    let mut priv_sec = Zeroizing::new(Vec::new());
    priv_sec.extend_from_slice(&check);
    priv_sec.extend_from_slice(&check);
    put_str(&mut priv_sec, KEY_TYPE.as_bytes());
    put_str(&mut priv_sec, pk);
    let mut both = Zeroizing::new(seed.to_vec());
    both.extend_from_slice(pk);
    put_str(&mut priv_sec, &both);
    put_str(&mut priv_sec, b"ccsd");
    let mut pad = 1u8;
    while priv_sec.len() % 8 != 0 {
        priv_sec.push(pad);
        pad += 1;
    }
    let mut body = Zeroizing::new(Vec::new());
    body.extend_from_slice(b"openssh-key-v1\0");
    put_str(&mut body, b"none");
    put_str(&mut body, b"none");
    put_str(&mut body, b"");
    put_u32(&mut body, 1);
    put_str(&mut body, &public_blob(pk));
    put_str(&mut body, &priv_sec);
    let b64 = Zeroizing::new(STANDARD.encode(&*body));
    let mut out = Zeroizing::new(Vec::new());
    out.extend_from_slice(b"-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for chunk in b64.as_bytes().chunks(70) {
        out.extend_from_slice(chunk);
        out.push(b'\n');
    }
    out.extend_from_slice(b"-----END OPENSSH PRIVATE KEY-----\n");
    out
}

/// A key revocation list (PROTOCOL.krl) naming certificates of one CA by key
/// id. Unsigned: the server trusts the file by its path.
pub fn build_krl(
    ca_blob: &[u8],
    key_ids: &BTreeSet<String>,
    krl_version: u64,
    generated: u64,
) -> Vec<u8> {
    let mut k = Vec::new();
    k.extend_from_slice(b"SSHKRL\n\0");
    put_u32(&mut k, 1);
    put_u64(&mut k, krl_version);
    put_u64(&mut k, generated);
    put_u64(&mut k, 0);
    put_str(&mut k, b"");
    put_str(&mut k, b"ccsd");
    if !key_ids.is_empty() {
        let mut sec = Vec::new();
        put_str(&mut sec, ca_blob);
        put_str(&mut sec, b"");
        let mut ids = Vec::new();
        for id in key_ids {
            put_str(&mut ids, id.as_bytes());
        }
        sec.push(0x23);
        put_str(&mut sec, &ids);
        k.push(1);
        put_str(&mut k, &sec);
    }
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ca() -> RingCa {
        RingCa::from_seed(&[7u8; 32]).unwrap()
    }

    fn spec(pk: &[u8; 32]) -> CertSpec<'_> {
        CertSpec {
            user_pk: pk,
            serial: 9,
            key_id: "ccsd-aa",
            principal: "deploy",
            valid_after: 100,
            valid_before: 400,
            source_address: None,
            permit_pty: true,
        }
    }

    #[test]
    fn a_built_certificate_parses_and_carries_only_the_template() {
        let pk = [3u8; 32];
        let blob = build_cert(&spec(&pk), &ca()).unwrap();
        let p = parse_cert(&blob).unwrap();
        assert_eq!(p.principals, ["deploy"]);
        assert_eq!((p.serial, p.valid_after, p.valid_before), (9, 100, 400));
        assert_eq!(p.extension_names, ["permit-pty"]);
        assert!(p.critical_names.is_empty());
        assert_eq!(p.ca_blob, ca().public_blob());
    }

    #[test]
    fn an_altered_certificate_fails_its_signature() {
        let pk = [3u8; 32];
        let mut blob = build_cert(&spec(&pk), &ca()).unwrap();
        let at = blob.windows(6).position(|w| w == b"deploy").unwrap();
        blob[at] = b'D';
        assert!(parse_cert(&blob).is_none());
    }

    #[test]
    fn no_forwarding_extension_is_ever_written() {
        let pk = [3u8; 32];
        let blob = build_cert(&spec(&pk), &ca()).unwrap();
        let text = String::from_utf8_lossy(&blob);
        for bad in ["agent-forwarding", "port-forwarding", "X11", "user-rc"] {
            assert!(!text.contains(bad));
        }
    }
}
