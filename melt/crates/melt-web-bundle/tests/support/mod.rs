//! A test signer with a key made in memory, and the golden dist. `melt-cli`'s `tests/web_bundle.rs` includes this file.
//!
//! No private key is ever written anywhere.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use melt_web_bundle::{
    sign, ManifestSignature, ManifestSigner, SignOptions, Signed, SignerError, TrustedKey,
};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePublicKey as _, LineEnding};
use sha2::{Digest as _, Sha256};
pub use tempfile::TempDir;

/// The golden dist, listed in an order that is not the byte order of the names.
pub const GOLDEN_DIST: &[(&str, &[u8])] = &[
    (
        "index.html",
        b"<!doctype html>\n<script src=\"app.js\"></script>\n",
    ),
    ("app.js", b"console.log(\"web\");\n"),
    ("app.css", b"body { margin: 0 }\n"),
    ("app.3f2a1b9c.js", b"export const build = 1;\n"),
    ("Zeta.txt", b"upper case sorts first\n"),
    ("_headers", b"x-frame-options: DENY\n"),
    ("a-b.js", b"1\n"),
    ("a.b.js", b"2\n"),
    ("a_b.js", b"3\n"),
    ("10.js", b"ten\n"),
    ("9.js", b"nine\n"),
    ("favicon.ico", &[0, 0, 1, 0, 255, 254]),
    ("empty", b""),
    ("robots.txt", b"User-agent: *\n"),
];

/// The options the golden manifest was made with.
pub fn golden_options() -> SignOptions {
    SignOptions {
        environment: "dev".into(),
        name: "web".into(),
        version: 7,
        build_id: "2026.11.23-1".into(),
        git_sha: "99b001a30f22c30cd43b1746b58088cadc7f73cb".into(),
    }
}

/// The bytes CCSD signs for format 2, spelled out here so the tests do not take them from the crate under test.
pub fn ccsd_bytes(manifest: &[u8]) -> Vec<u8> {
    [&b"ccsd-typed-sign-v1\0"[..], &[0x02], manifest].concat()
}

/// A `ManifestSigner` that signs as CCSD does, with a key that lives only in this process.
pub struct TestSigner {
    key: SigningKey,
    /// How many times the signer was asked.
    pub calls: usize,
}

impl TestSigner {
    pub fn new() -> TestSigner {
        loop {
            let mut scalar = [0u8; 32];
            getrandom::fill(&mut scalar).unwrap();
            if let Ok(key) = SigningKey::from_slice(&scalar) {
                return TestSigner { key, calls: 0 };
            }
        }
    }

    /// The private scalar, for the test that proves it never reaches disk.
    pub fn secret_bytes(&self) -> Vec<u8> {
        self.key.to_bytes().to_vec()
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        *self.key.verifying_key()
    }

    pub fn public_key(&self) -> [u8; 65] {
        let point = self.verifying_key().to_sec1_point(false);
        point.as_bytes().try_into().unwrap()
    }

    pub fn fingerprint(&self) -> String {
        Sha256::digest(self.public_key())[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// A low-S signature over exactly `bytes`.
    pub fn sign_raw(&self, bytes: &[u8]) -> [u8; 64] {
        let signature: Signature = self.key.sign(bytes);
        signature.normalize_s().to_bytes().into()
    }

    /// Writes the public half as PEM SubjectPublicKeyInfo.
    pub fn write_public_pem(&self, path: &Path) {
        let pem = self
            .verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        std::fs::write(path, pem).unwrap();
    }

    pub fn trusted(&self, dir: &Path) -> TrustedKey {
        let path = dir.join(format!("{}.pem", self.fingerprint()));
        self.write_public_pem(&path);
        TrustedKey::read(&path).unwrap()
    }
}

impl ManifestSigner for TestSigner {
    fn sign_manifest(
        &mut self,
        _version: u64,
        manifest: &[u8],
    ) -> Result<ManifestSignature, SignerError> {
        self.calls += 1;
        Ok(ManifestSignature {
            signature: self.sign_raw(&ccsd_bytes(manifest)),
            public_key: self.public_key(),
        })
    }
}

/// Makes `dir` and writes `files` into it in the order given.
pub fn write_dist(dir: &Path, files: &[(&str, &[u8])]) {
    std::fs::create_dir_all(dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}

/// A golden dist signed into `<tmp>/bundle`.
pub struct Fixture {
    pub tmp: TempDir,
    pub bundle: PathBuf,
    pub signer: TestSigner,
    pub signed: Signed,
}

impl Fixture {
    pub fn new() -> Fixture {
        let tmp = TempDir::new().unwrap();
        let dist = tmp.path().join("dist");
        let bundle = tmp.path().join("bundle");
        write_dist(&dist, GOLDEN_DIST);
        let mut signer = TestSigner::new();
        let signed = sign(&dist, &bundle, &golden_options(), &mut signer).unwrap();
        Fixture {
            tmp,
            bundle,
            signer,
            signed,
        }
    }

    /// Replaces `manifest.sig` with a line naming this fixture's key.
    pub fn write_signature(&self, signature: &[u8; 64]) {
        use base64::Engine as _;
        let line = format!(
            "es256 {} {}\n",
            self.signer.fingerprint(),
            base64::engine::general_purpose::STANDARD.encode(signature)
        );
        std::fs::write(self.bundle.join("manifest.sig"), line).unwrap();
    }

    /// Replaces the manifest and signs the new bytes with the trusted key.
    pub fn resign(&self, manifest: &[u8]) {
        std::fs::write(self.bundle.join("manifest.json"), manifest).unwrap();
        self.write_signature(&self.signer.sign_raw(&ccsd_bytes(manifest)));
    }
}
