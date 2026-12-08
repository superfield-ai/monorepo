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

#[cfg(test)]
mod tests {
    use super::*;
    use melt_cred::ccsd::Refusal;

    fn refused(code: u16, reason: &str) -> CcsdError {
        CcsdError::RuntimeRefused {
            code,
            reason: reason.into(),
        }
    }

    /// Every refusal branch of `named`, by the exact line an operator reads.
    #[test]
    fn every_refusal_branch_prints_its_own_wording() {
        let cases = [
            (refused(1, "anything"), "ccsd refused: unauthorized"),
            (refused(122, "Key(NotOwner)"), "ccsd refused: unauthorized"),
            (
                refused(119, "anything"),
                "ccsd refused: version already signed",
            ),
            (refused(122, "Key(Unknown)"), "ccsd refused: unknown key"),
            (
                refused(126, "SigningKey(NoSuchKey)"),
                "ccsd refused: unknown key",
            ),
            (
                refused(123, "anything"),
                "ccsd refused: environment not allowed",
            ),
            (refused(124, "anything"), "ccsd refused: name not allowed"),
            // A runtime refusal with no operator word keeps melt-cred's line, code and reason.
            (
                refused(112, "Malformed"),
                "ccsd refused (code 112): Malformed",
            ),
            (
                refused(122, "Key(Other)"),
                "ccsd refused (code 122): Key(Other)",
            ),
            (
                refused(126, "SigningKey(Other)"),
                "ccsd refused (code 126): SigningKey(Other)",
            ),
            // Any other error keeps its own line.
            (
                CcsdError::Io(std::io::Error::other("gone")),
                "ccsd socket: gone",
            ),
            (
                CcsdError::Refused(Refusal::Malformed),
                "ccsd refused: Malformed",
            ),
            (CcsdError::Protocol("odd".into()), "ccsd protocol: odd"),
            (
                CcsdError::MessageTooLong,
                &format!(
                    "message longer than {} bytes",
                    melt_cred::ccsd::MAX_MESSAGE_LEN
                ),
            ),
        ];
        for (error, line) in cases {
            assert_eq!(named(error).to_string(), line);
        }
    }
}
