//! The CCSD signer of `melt web-bundle sign` (`melt/docs/design/web-bundle.md`, "Sign through CCSD").
//!
//! The private key stays in CCSD. This process sends the manifest and gets back a signature and the public key.

use std::path::Path;
use std::time::Duration;

use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_web_bundle::{ManifestSignature, ManifestSigner, SignerError};

/// How long one read or write on CCSD's socket may take.
const CCSD_TIMEOUT: Duration = Duration::from_secs(30);

/// Signs with the durable code-signing key `key` (a name) of the `ccsd` at `socket`.
pub struct CcsdSigner<'a> {
    socket: &'a Path,
    key: &'a str,
}

impl<'a> CcsdSigner<'a> {
    pub fn new(socket: &'a Path, key: &'a str) -> CcsdSigner<'a> {
        CcsdSigner { socket, key }
    }
}

impl ManifestSigner for CcsdSigner<'_> {
    /// Connects here, not earlier, so a release `sign` refuses never reaches CCSD.
    fn sign_manifest(
        &mut self,
        version: u64,
        manifest: &[u8],
    ) -> Result<ManifestSignature, SignerError> {
        let mut ccsd = CcsdClient::connect(self.socket, CCSD_TIMEOUT).map_err(named)?;
        let key = ccsd.signing_key_public(self.key).map_err(named)?;
        let signature = ccsd
            .sign_release_manifest(&key.key_id, version, manifest)
            .map_err(named)?;
        Ok(ManifestSignature {
            signature,
            public_key: key.public_key,
        })
    }
}

/// The line `melt` prints for `error`. A refusal an operator can act on is printed by name. Any other error keeps
/// [`CcsdError`]'s own line, so a socket failure reads `ccsd socket: ...`. The numbers are CCSD's refusal codes
/// (ccsd ADR 0040).
fn named(error: CcsdError) -> SignerError {
    if let CcsdError::RuntimeRefused { code, reason } = &error {
        let name = match (*code, reason.as_str()) {
            (1, _) | (122, "Key(NotOwner)") => "unauthorized",
            (119, _) => "version already signed",
            (122, "Key(Unknown)") | (126, "SigningKey(NoSuchKey)") => "unknown key",
            (123, _) => "environment not allowed",
            (124, _) => "name not allowed",
            _ => return Box::new(error),
        };
        return format!("ccsd refused: {name}").into();
    }
    Box::new(error)
}
