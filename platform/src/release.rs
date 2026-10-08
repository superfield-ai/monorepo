//! The signed `sf` CLI release (`platform/docs/onboarding.md`, section 2).
//!
//! `superfield-platform release --version X.Y.Z --key <pem> --out <dir>` cuts a release from a tagged
//! monorepo commit. It refuses unless HEAD is exactly at the tag `platform/vX.Y.Z` and the working tree is
//! clean. It builds `sf` for the host target, or takes a built one with `--artifact`, and writes four
//! files: the artifact `sf-<target triple>`, `manifest.json`, `manifest.sig`, and `release.pub.pem`.
//!
//! The manifest names the version, the tag, the commit, the time, and each artifact's target, file name,
//! SHA-256, and size. `manifest.sig` is an ES256 signature (ECDSA P-256 over SHA-256) of the exact
//! manifest bytes, DER encoded, so plain `openssl dgst -sha256 -verify release.pub.pem -signature
//! manifest.sig manifest.json` checks it. The signing key is an operator-held PEM file that only its owner
//! may read. It is not a CCSD key: CCSD signs only with its proof-of-possession domain prefix.
//!
//! The API serves a release directory named by `PLATFORM_CLI_RELEASE_DIR`. [`Release::load`] checks the
//! signature and every artifact digest before the server starts, so a tampered directory is never served.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{DerSignature, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey, LineEnding};
use sha2::{Digest, Sha256};

pub const MANIFEST: &str = "manifest.json";
pub const SIGNATURE: &str = "manifest.sig";
pub const PUBLIC_KEY: &str = "release.pub.pem";
/// Release tags are `<group>/v<version>`, as `forgectl release-tag` makes them.
pub const TAG_PREFIX: &str = "platform/v";

/// The served paths. They are open, like the discovery document.
pub const STABLE_PATH: &str = "/v1/cli/releases/stable";
pub const SIGNATURE_PATH: &str = "/v1/cli/releases/stable.sig";
pub const KEY_PATH: &str = "/v1/cli/releases/key.pem";
pub const ARTIFACT_PREFIX: &str = "/v1/cli/releases/";

type Result<T> = std::result::Result<T, String>;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `X.Y.Z`, three whole numbers.
pub fn is_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A file name the release may hold: one path segment, plain characters.
fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

// ---- Cutting a release ----

struct Options {
    version: String,
    key: PathBuf,
    out: PathBuf,
    repo: PathBuf,
    artifact: Option<PathBuf>,
}

const USAGE: &str = "usage: superfield-platform release --version X.Y.Z --key <pem> --out <dir> [--repo <dir>] [--artifact <sf binary>]";

fn parse(args: &[String]) -> Result<Options> {
    let (mut version, mut key, mut out, mut repo, mut artifact) = (None, None, None, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value. {USAGE}"))?
            .clone();
        match flag.as_str() {
            "--version" => version = Some(value),
            "--key" => key = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            "--repo" => repo = Some(PathBuf::from(value)),
            "--artifact" => artifact = Some(PathBuf::from(value)),
            other => return Err(format!("unknown option {other}. {USAGE}")),
        }
    }
    let (Some(version), Some(key), Some(out)) = (version, key, out) else {
        return Err(USAGE.into());
    };
    if !is_version(&version) {
        return Err(format!("--version must be X.Y.Z, not {version}"));
    }
    Ok(Options {
        version,
        key,
        out,
        repo: repo.unwrap_or_else(|| PathBuf::from(".")),
        artifact,
    })
}

/// Read the operator's release key. A key file that group or others can read is refused.
pub fn read_signing_key(path: &Path) -> Result<SigningKey> {
    let mode = fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable by group or others (mode {mode:o}); run chmod 600 on it",
            path.display()
        ));
    }
    let pem =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // PKCS#8 (`openssl genpkey`) or SEC1 (`openssl ecparam -genkey`).
    SigningKey::from_pkcs8_pem(&pem)
        .ok()
        .or_else(|| {
            p256::SecretKey::from_sec1_pem(&pem)
                .ok()
                .map(SigningKey::from)
        })
        .ok_or_else(|| format!("{} is not a P-256 private key in PEM", path.display()))
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// HEAD must sit exactly at `platform/v<version>` in a clean tree. Returns the tag and the commit.
pub fn check_checkout(repo: &Path, version: &str) -> Result<(String, String)> {
    let tag = format!("{TAG_PREFIX}{version}");
    let dirty = git(repo, &["status", "--porcelain", "--untracked-files=all"])?;
    if !dirty.is_empty() {
        return Err(format!(
            "the working tree at {} is not clean; commit or remove every change, then tag and release",
            repo.display()
        ));
    }
    let tags = git(repo, &["tag", "--points-at", "HEAD"])?;
    let platform_tags: Vec<&str> = tags.lines().filter(|t| t.starts_with(TAG_PREFIX)).collect();
    if !platform_tags.contains(&tag.as_str()) {
        return Err(if platform_tags.is_empty() {
            format!("HEAD is not at a release tag; check out {tag} (made by forgectl release-tag platform {version})")
        } else {
            format!(
                "HEAD is tagged {}, not {tag}; release the version the tag names",
                platform_tags.join(", ")
            )
        });
    }
    let commit = git(repo, &["rev-parse", "HEAD"])?;
    let tagged = git(repo, &["rev-parse", &format!("{tag}^{{commit}}")])?;
    if tagged != commit {
        return Err(format!("{tag} does not point at HEAD"));
    }
    Ok((tag, commit))
}

fn host_triple() -> Result<String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| format!("cannot run rustc to name the host target: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|t| t.trim().to_string())
        .ok_or_else(|| "rustc did not name the host target".into())
}

/// Build `sf` in release mode from the checkout, for the host target only.
fn build_sf(repo: &Path) -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .current_dir(repo)
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "superfield-platform",
            "--bin",
            "sf",
            "--message-format=json",
        ])
        .output()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo build of sf failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["executable"].as_str().map(PathBuf::from))
        .find(|p| p.file_name().is_some_and(|n| n == "sf"))
        .ok_or_else(|| "cargo reported no sf executable".into())
}

/// The manifest text for one release. Pretty JSON, ending in a newline. These bytes are what is signed.
pub fn manifest_text(
    version: &str,
    tag: &str,
    commit: &str,
    created_at: u64,
    artifacts: &[serde_json::Value],
) -> String {
    let doc = serde_json::json!({
        "name": "sf",
        "version": version,
        "tag": tag,
        "commit": commit,
        "created_at": created_at,
        "artifacts": artifacts,
    });
    let mut text = serde_json::to_string_pretty(&doc).expect("JSON");
    text.push('\n');
    text
}

/// Sign the exact bytes: ES256, DER encoded.
pub fn sign(key: &SigningKey, bytes: &[u8]) -> Vec<u8> {
    let sig: Signature = key.sign(bytes);
    sig.to_der().as_bytes().to_vec()
}

/// `superfield-platform release ...`.
pub fn run(args: &[String]) -> Result<()> {
    let o = parse(args)?;
    let key = read_signing_key(&o.key)?;
    let (tag, commit) = check_checkout(&o.repo, &o.version)?;
    if o.out.exists()
        && fs::read_dir(&o.out)
            .map_err(|e| format!("cannot read {}: {e}", o.out.display()))?
            .next()
            .is_some()
    {
        return Err(format!(
            "{} is not empty; give an empty or new --out",
            o.out.display()
        ));
    }
    let built = match o.artifact {
        Some(p) => p,
        None => build_sf(&o.repo)?,
    };
    let triple = host_triple()?;
    let file = format!("sf-{triple}");
    if !is_file_name(&file) {
        return Err(format!(
            "the host target {triple} is not a usable file name"
        ));
    }
    let bytes = fs::read(&built).map_err(|e| format!("cannot read {}: {e}", built.display()))?;
    let artifact = serde_json::json!({
        "target": triple,
        "file": file,
        "sha256": hex(&Sha256::digest(&bytes)),
        "size": bytes.len(),
    });
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let manifest = manifest_text(&o.version, &tag, &commit, created_at, &[artifact]);
    let public = key
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .map_err(|e| format!("cannot encode the public key: {e}"))?;

    fs::create_dir_all(&o.out).map_err(|e| format!("cannot create {}: {e}", o.out.display()))?;
    let write = |name: &str, data: &[u8]| {
        fs::write(o.out.join(name), data).map_err(|e| format!("cannot write {name}: {e}"))
    };
    write(&file, &bytes)?;
    fs::set_permissions(o.out.join(&file), fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("cannot mark {file} executable: {e}"))?;
    write(MANIFEST, manifest.as_bytes())?;
    write(SIGNATURE, &sign(&key, manifest.as_bytes()))?;
    write(PUBLIC_KEY, public.as_bytes())?;
    println!(
        "released sf {} ({tag}, {commit}) for {triple} into {}",
        o.version,
        o.out.display()
    );
    Ok(())
}

// ---- Serving a release ----

/// One artifact the server holds.
pub struct Artifact {
    pub file: String,
    pub path: PathBuf,
}

/// A checked release directory: the signature verifies and every artifact matches its digest.
pub struct Release {
    pub manifest: Vec<u8>,
    pub signature: Vec<u8>,
    pub public_key_pem: String,
    pub version: String,
    pub doc: serde_json::Value,
    pub artifacts: Vec<Artifact>,
}

impl Release {
    /// The release named by `PLATFORM_CLI_RELEASE_DIR`, or `None` when it is unset.
    pub fn from_env() -> Result<Option<Release>> {
        match std::env::var_os("PLATFORM_CLI_RELEASE_DIR").filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(dir) => Release::load(Path::new(&dir)).map(Some),
        }
    }

    pub fn load(dir: &Path) -> Result<Release> {
        let read = |name: &str| {
            fs::read(dir.join(name)).map_err(|e| format!("CLI release: cannot read {name}: {e}"))
        };
        let manifest = read(MANIFEST)?;
        let signature = read(SIGNATURE)?;
        let public_key_pem = String::from_utf8(read(PUBLIC_KEY)?)
            .map_err(|_| "CLI release: the public key is not PEM text".to_string())?;
        let key = VerifyingKey::from_public_key_pem(&public_key_pem)
            .map_err(|_| "CLI release: the public key is not a P-256 key".to_string())?;
        let sig = DerSignature::try_from(signature.as_slice())
            .map_err(|_| "CLI release: the signature is not DER".to_string())?;
        key.verify(&manifest, &sig)
            .map_err(|_| "CLI release: the manifest signature does not verify".to_string())?;
        let doc: serde_json::Value = serde_json::from_slice(&manifest)
            .map_err(|_| "CLI release: the manifest is not JSON".to_string())?;
        let version = doc["version"]
            .as_str()
            .filter(|v| is_version(v))
            .ok_or("CLI release: the manifest has no version")?
            .to_string();
        let mut artifacts = Vec::new();
        for a in doc["artifacts"]
            .as_array()
            .ok_or("CLI release: no artifacts")?
        {
            let (Some(file), Some(digest)) = (a["file"].as_str(), a["sha256"].as_str()) else {
                return Err("CLI release: an artifact has no file or sha256".into());
            };
            if !is_file_name(file) || [MANIFEST, SIGNATURE, PUBLIC_KEY].contains(&file) {
                return Err(format!("CLI release: bad artifact file name {file}"));
            }
            let path = dir.join(file);
            let bytes =
                fs::read(&path).map_err(|e| format!("CLI release: cannot read {file}: {e}"))?;
            if hex(&Sha256::digest(&bytes)) != digest {
                return Err(format!(
                    "CLI release: {file} does not match its manifest digest"
                ));
            }
            artifacts.push(Artifact {
                file: file.to_string(),
                path,
            });
        }
        Ok(Release {
            manifest,
            signature,
            public_key_pem,
            version,
            doc,
            artifacts,
        })
    }

    /// The artifact at `/v1/cli/releases/<version>/<file>`.
    pub fn artifact(&self, version: &str, file: &str) -> Option<&Artifact> {
        (version == self.version)
            .then(|| self.artifacts.iter().find(|a| a.file == file))
            .flatten()
    }

    /// What the per-pairing discovery document says about this release.
    pub fn discovery(&self, origin: &str) -> serde_json::Value {
        let artifacts: Vec<serde_json::Value> = self.doc["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                serde_json::json!({
                    "target": a["target"],
                    "file": a["file"],
                    "sha256": a["sha256"],
                    "size": a["size"],
                    "url": format!("{origin}{ARTIFACT_PREFIX}{}/{}", self.version, a["file"].as_str().unwrap_or("")),
                })
            })
            .collect();
        serde_json::json!({
            "version": self.version,
            "tag": self.doc["tag"],
            "commit": self.doc["commit"],
            "manifest_url": format!("{origin}{STABLE_PATH}"),
            "signature_url": format!("{origin}{SIGNATURE_PATH}"),
            "signing_key": self.public_key_pem,
            "signing_key_url": format!("{origin}{KEY_PATH}"),
            "artifacts": artifacts,
        })
    }
}

/// True for `/v1/cli/releases/<version>/<file>`, the one open path shape for artifacts.
pub fn is_artifact_path(path: &str) -> bool {
    path.strip_prefix(ARTIFACT_PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(v, f)| is_version(v) && is_file_name(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_paths_are_narrow() {
        assert!(is_version("0.0.1") && is_version("12.3.40"));
        assert!(!is_version("1.2") && !is_version("1.2.x") && !is_version("1..2"));
        assert!(is_artifact_path(
            "/v1/cli/releases/0.0.1/sf-x86_64-unknown-linux-gnu"
        ));
        assert!(!is_artifact_path("/v1/cli/releases/0.0.1/a/b"));
        assert!(!is_artifact_path("/v1/cli/releases/stable"));
        assert!(!is_artifact_path("/v1/cli/releases/0.0.1/..secret"));
        assert!(!is_artifact_path("/v1/cli/releases/latest/sf"));
    }

    #[test]
    fn a_signature_verifies_over_the_exact_bytes_only() {
        let key = melt_auth::token::generate_signing_key().unwrap();
        let text = manifest_text("0.0.1", "platform/v0.0.1", "abc", 1, &[]);
        let der = sign(&key, text.as_bytes());
        let sig = DerSignature::try_from(der.as_slice()).unwrap();
        assert!(key.verifying_key().verify(text.as_bytes(), &sig).is_ok());
        let tampered = text.replace("0.0.1", "0.0.2");
        assert!(key
            .verifying_key()
            .verify(tampered.as_bytes(), &sig)
            .is_err());
    }
}
