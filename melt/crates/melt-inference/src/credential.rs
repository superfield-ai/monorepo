//! Where the API key comes from. `CredentialSource` is the seam. melt-cred's lease API is not built yet
//! (`melt/crates/melt-cred/src/lib.rs`), so the interim source is a sealed file: the key is encrypted with
//! `melt_cred::kms` under master keys from a `melt_cred::keyfile` file, and stored in a second file. Both files must
//! be private to their owner. When leases land, a lease source replaces this one behind the same trait.
//!
//! The key lives in an [`ApiKey`], which zeroes its memory on drop and prints as `<redacted>` everywhere.

use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use melt_cred::keyfile::{self, KeyFileError};
use zeroize::Zeroizing;

/// An API key. `Debug` and `Display` never show it.
#[derive(Clone)]
pub struct ApiKey(Zeroizing<String>);

impl ApiKey {
    pub fn new(key: impl Into<String>) -> ApiKey {
        ApiKey(Zeroizing::new(key.into()))
    }

    /// The key itself, for the one header that carries it. Never log or format the result.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

impl fmt::Display for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Why a key could not be loaded. No variant carries key material.
#[derive(Debug)]
pub enum CredentialError {
    /// The master key file was refused by `melt_cred::keyfile` (missing, a loose mode, a wrong owner, bad lines).
    MasterKeys(KeyFileError),
    /// The sealed key file is missing or unreadable.
    Io(std::io::Error),
    /// The sealed key file lets group or world in. Carries the mode bits.
    TooPermissive(u32),
    /// The sealed key file is not a regular file.
    NotRegular,
    /// The sealed key file exists and refuses to be overwritten.
    Exists,
    /// The envelope did not decrypt under these master keys, key id and context.
    Unseal,
    /// The unsealed key is not UTF-8.
    NotUtf8,
    /// A credential lease was refused because its length is not allowed. Not a key file problem. Carries both
    /// lease times.
    LeaseTtl {
        requested: std::time::Duration,
        allowed: std::time::Duration,
    },
    /// A credential lease was refused for another reason. `reason` is the lease error's text, which carries no
    /// secret. Not a key file problem.
    Lease { reason: String },
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialError::MasterKeys(e) => write!(f, "credential master keys: {e}"),
            CredentialError::Io(e) => write!(f, "sealed key file: {e}"),
            CredentialError::TooPermissive(m) => write!(
                f,
                "sealed key file mode {m:o} lets other users in. It must be 0600 or 0400"
            ),
            CredentialError::NotRegular => write!(f, "sealed key file must be a regular file"),
            CredentialError::Exists => write!(f, "sealed key file already exists"),
            CredentialError::Unseal => write!(f, "sealed key did not decrypt"),
            CredentialError::NotUtf8 => write!(f, "sealed key is not UTF-8"),
            CredentialError::LeaseTtl { requested, allowed } => write!(
                f,
                "credential lease refused: requested {}s, the policy allows at most {}s",
                requested.as_secs(),
                allowed.as_secs()
            ),
            CredentialError::Lease { reason } => write!(f, "credential lease refused: {reason}"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// A source of the API key. The client calls `load` once per call or submission, after admission and before it
/// sends, so a refused request never touches the key. For a batch taken in two parts, that one load is in
/// `InferenceClient::prepare_batch`.
pub trait CredentialSource: Send + Sync {
    fn load(&self) -> Result<ApiKey, CredentialError>;
}

/// A key held in memory, for tests and development.
#[derive(Debug, Clone)]
pub struct StaticKey(pub ApiKey);

impl CredentialSource for StaticKey {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        Ok(self.0.clone())
    }
}

/// The interim sealed-file source. `master_keys` is a `melt_cred::keyfile` file. `sealed_key` holds one
/// `melt_cred::kms` envelope of the API key, bound to `key_id` and `context`.
#[derive(Debug, Clone)]
pub struct SealedFileSource {
    master_keys: PathBuf,
    sealed_key: PathBuf,
    key_id: String,
    context: String,
}

/// The key id the envelope is bound to unless the app names another.
pub const DEFAULT_KEY_ID: &str = "melt-inference.api-key";

impl SealedFileSource {
    pub fn new(
        master_keys: impl Into<PathBuf>,
        sealed_key: impl Into<PathBuf>,
    ) -> SealedFileSource {
        SealedFileSource {
            master_keys: master_keys.into(),
            sealed_key: sealed_key.into(),
            key_id: DEFAULT_KEY_ID.to_string(),
            context: "default".to_string(),
        }
    }

    /// Bind the envelope to a context, such as the provider and account the key belongs to.
    pub fn with_context(mut self, context: impl Into<String>) -> SealedFileSource {
        self.context = context.into();
        self
    }

    /// Seal `key` into the sealed key file, created with mode 0600. Refuses to overwrite an existing file.
    pub fn seal(&self, key: &ApiKey) -> Result<(), CredentialError> {
        let kms = keyfile::load(&self.master_keys).map_err(CredentialError::MasterKeys)?;
        let envelope = kms
            .encrypt(&self.key_id, &self.context, key.expose().as_bytes())
            .map_err(|_| CredentialError::Unseal)?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.sealed_key)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    CredentialError::Exists
                } else {
                    CredentialError::Io(e)
                }
            })?;
        f.write_all(envelope.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(CredentialError::Io)
    }

    fn read_sealed(path: &Path) -> Result<Zeroizing<String>, CredentialError> {
        let resolved = fs::canonicalize(path).map_err(CredentialError::Io)?;
        let mut file = fs::File::open(&resolved).map_err(CredentialError::Io)?;
        let meta = file.metadata().map_err(CredentialError::Io)?;
        if !meta.file_type().is_file() {
            return Err(CredentialError::NotRegular);
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(CredentialError::TooPermissive(mode));
        }
        let mut text = Zeroizing::new(String::new());
        file.read_to_string(&mut text)
            .map_err(CredentialError::Io)?;
        Ok(text)
    }
}

impl CredentialSource for SealedFileSource {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        let kms = keyfile::load(&self.master_keys).map_err(CredentialError::MasterKeys)?;
        let envelope = Self::read_sealed(&self.sealed_key)?;
        let plain = kms
            .decrypt(&self.key_id, &self.context, envelope.trim())
            .map_err(|_| CredentialError::Unseal)?;
        let text = std::str::from_utf8(&plain).map_err(|_| CredentialError::NotUtf8)?;
        Ok(ApiKey::new(text))
    }
}
