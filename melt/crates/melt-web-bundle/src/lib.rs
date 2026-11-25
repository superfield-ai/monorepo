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

/// The content type of a bundle file, by its extension.
pub fn content_type(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1 {
        "js" | "mjs" => Some("text/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "html" => Some("text/html; charset=utf-8"),
        "json" => Some("application/json; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "woff2" => Some("font/woff2"),
        _ => None,
    }
}

/// True for `name-<hash>.ext`, the shape the build gives every script and stylesheet. Such a name changes with its
/// contents, so it may be cached for good.
pub fn is_hashed(name: &str) -> bool {
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    stem.rsplit_once('-').is_some_and(|(_, hash)| {
        hash.len() >= 8
            && hash
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_names_are_recognized() {
        assert!(is_hashed("index-390wstww.js"));
        assert!(is_hashed("melt-telemetry-54d4fe7e.js"));
        assert!(!is_hashed("index.html"));
        assert!(!is_hashed("main.js"));
        assert!(!is_hashed("a-b.js"));
    }

    #[test]
    fn mjs_is_javascript_and_unknown_extensions_have_no_type() {
        let mjs = content_type("index-pxtgym3d.mjs");
        assert_eq!(mjs, Some("text/javascript; charset=utf-8"));
        assert_eq!(mjs, content_type("index-pxtgym3d.js"));
        assert_eq!(content_type("a.wasm"), None);
        assert_eq!(content_type("LICENSE"), None);
        assert!(is_hashed("index-pxtgym3d.mjs"));
    }
}
