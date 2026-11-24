//! A signed static web bundle (`melt/docs/design/web-bundle.md`).
//!
//! A bundle is one directory: every dist file at its top, plus `manifest.json` and `manifest.sig`. `manifest.json` is
//! the canonical manifest, and `manifest.sig` is one ES256 signature over [`TYPED_SIGN_DOMAIN`], the byte
//! [`FORMAT_MELT_RELEASE_MANIFEST`] and those bytes.
//!
//! This crate holds no private key and makes no CCSD call. [`sign`] hands the manifest to a [`ManifestSigner`].
//! [`verify`] needs only a pinned public key ([`TrustedKey`]).

mod bundle;
mod manifest;
mod signature;

pub use bundle::{sign, verify, Refusal, SignError, SignOptions, Signed, Verified};
pub use ccsd_protocol::TYPED_SIGN_DOMAIN;
pub use manifest::{
    FileEntry, Manifest, ManifestError, MANIFEST_FILE, MAX_FILES, MAX_MANIFEST_LEN, MAX_VERSION,
    SIGNATURE_FILE,
};
pub use signature::{
    fingerprint, signed_bytes, ManifestSignature, ManifestSigner, SignerError, TrustedKey,
    FORMAT_MELT_RELEASE_MANIFEST,
};
