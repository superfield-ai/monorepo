//! The PKCS#11 seal backend (ADR 0005 seal contract, ADR 0022 item 8): a
//! [`SealBackend`] whose KEK is wrapped by an AES-256 key held inside a PKCS#11
//! token. The token key is generated in the token, sensitive and never
//! extractable ([`Pkcs11Seal::open`] refuses any other). The KEK exists on disk
//! only as AES-GCM ciphertext made by the token (`pkcs11.kek`, mode 0600 in a
//! 0700 directory). Every seal, unseal and health check asks the token to
//! unwrap it again, so a token that is gone fails the very next call closed
//! ([`SealError::Unavailable`]). There is no fallback to [`crate::seal::SoftwareSeal`]
//! or to any cached key.
//!
//! Blobs have the format and binding of the software seal (`seal::seal_blob`):
//! the binding names the store, incarnation, key, epoch and this backend's
//! configuration digest, so a blob opens only under its own binding.
//!
//! Tier. Qualified on 11 December 2026 against SoftHSM2 2.7.0, a software
//! token, at the tier [`PKCS11_SEAL_TIER`] (`pkcs11-software-token`, owner
//! decision of 11 December 2026, feature `ccsd-m5-two-host-evidence-optional`).
//! [`Capabilities`] never claims hardware: the unwrapped KEK returns to process
//! memory while a call runs, and a software token keeps its key in files of
//! this UID, so it does not resist host root. A hardware token is an optional
//! swap behind this same adapter and is not proven.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::error::{Error as CkError, RvError};
use cryptoki::mechanism::aead::GcmParams;
use cryptoki::mechanism::Mechanism;
use cryptoki::object::{Attribute, AttributeType, KeyType, ObjectClass, ObjectHandle};
use cryptoki::session::{Session, UserType};
use cryptoki::slot::Slot;
use cryptoki::types::AuthPin;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::seal::{
    check_blob_shape, open_blob, seal_blob, Binding, Capabilities, Health, SealBackend, SealError,
    UnsealAuth, KEY_LEN, MAX_PLAINTEXT,
};

/// The tier every record of this backend names. Never "hardware".
pub const PKCS11_SEAL_TIER: &str = "pkcs11-software-token";
/// The wrapped KEK file in the backend's directory.
pub const WRAPPED_KEK_FILE: &str = "pkcs11.kek";
const MAGIC: &[u8; 8] = b"CCSDP11K";
const KEY_ID_LEN: usize = 16;
const IV_LEN: usize = 12;
const TAG_BITS: u64 = 128;
/// `magic || epoch || CKA_ID of the token key || iv || KEK ciphertext || tag`.
const FILE_LEN: usize = 8 + 8 + KEY_ID_LEN + IV_LEN + KEY_LEN + 16;
const WRAP_AAD: &[u8] = b"ccsd-pkcs11-wrapped-kek-v1\0";

/// Where the token and its key are. The PIN is the token user's PIN.
#[derive(Clone)]
pub struct Pkcs11SealConfig {
    /// The PKCS#11 module (`.so`), loaded at run time.
    pub module: PathBuf,
    pub token_label: String,
    pub pin: Zeroizing<String>,
    /// The label of the AES wrapping key on the token.
    pub key_label: String,
    /// The 0700 directory that holds [`WRAPPED_KEK_FILE`].
    pub dir: PathBuf,
}

impl std::fmt::Debug for Pkcs11SealConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkcs11SealConfig")
            .field("module", &self.module)
            .field("token_label", &self.token_label)
            .field("key_label", &self.key_label)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// What the module and the token say about themselves, for the run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFacts {
    pub module: PathBuf,
    pub library: String,
    pub library_version: String,
    pub cryptoki_version: String,
    pub slot: u64,
    pub token_label: String,
    pub token_model: String,
    pub token_serial: String,
}

/// The wrapped KEK as it sits on disk.
#[derive(Clone)]
struct Wrapped {
    epoch: u64,
    key_id: [u8; KEY_ID_LEN],
    iv: [u8; IV_LEN],
    ct: Vec<u8>,
}

/// The backend. It holds the module context and the wrapped KEK, never the
/// KEK itself between calls.
pub struct Pkcs11Seal {
    ctx: Pkcs11,
    cfg: Pkcs11SealConfig,
    wrapped: Wrapped,
    digest: [u8; 32],
}

impl std::fmt::Debug for Pkcs11Seal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkcs11Seal")
            .field("token_label", &self.cfg.token_label)
            .field("key_label", &self.cfg.key_label)
            .field("epoch", &self.wrapped.epoch)
            .finish_non_exhaustive()
    }
}

/// Loads and initializes the module. A module this process initialized
/// already is accepted. Any failure is `Unavailable`: no token, no seal.
fn load(module: &Path) -> Result<Pkcs11, SealError> {
    let ctx = Pkcs11::new(module).map_err(|_| SealError::Unavailable)?;
    match ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)) {
        Ok(()) | Err(CkError::Pkcs11(RvError::CryptokiAlreadyInitialized, _)) => Ok(ctx),
        Err(_) => Err(SealError::Unavailable),
    }
}

/// The one slot whose initialized token carries `label`.
fn slot_of(ctx: &Pkcs11, label: &str) -> Result<Slot, SealError> {
    let mut hits = Vec::new();
    for s in ctx
        .get_slots_with_initialized_token()
        .map_err(|_| SealError::Unavailable)?
    {
        let t = ctx.get_token_info(s).map_err(|_| SealError::Unavailable)?;
        if t.label().trim_end() == label {
            hits.push(s);
        }
    }
    match hits.as_slice() {
        [one] => Ok(*one),
        _ => Err(SealError::Unavailable),
    }
}

fn user_session(ctx: &Pkcs11, cfg: &Pkcs11SealConfig, rw: bool) -> Result<Session, SealError> {
    let slot = slot_of(ctx, &cfg.token_label)?;
    let session = if rw {
        ctx.open_rw_session(slot)
    } else {
        ctx.open_ro_session(slot)
    }
    .map_err(|_| SealError::Unavailable)?;
    let pin = AuthPin::new(cfg.pin.as_str().into());
    match session.login(UserType::User, Some(&pin)) {
        Ok(()) | Err(CkError::Pkcs11(RvError::UserAlreadyLoggedIn, _)) => Ok(session),
        Err(_) => Err(SealError::AuthorizationDenied),
    }
}

/// The one AES secret key with `label`, checked to be held only by the token:
/// generated there (`CKA_LOCAL`), sensitive since creation and never
/// extractable. Returns its handle and `CKA_ID`.
fn token_key(session: &Session, label: &str) -> Result<(ObjectHandle, Vec<u8>), SealError> {
    let found = session
        .find_objects(&[
            Attribute::Class(ObjectClass::SECRET_KEY),
            Attribute::Label(label.as_bytes().to_vec()),
        ])
        .map_err(|_| SealError::Unavailable)?;
    let [key] = found.as_slice() else {
        return Err(SealError::Unavailable);
    };
    let attrs = session
        .get_attributes(
            *key,
            &[
                AttributeType::KeyType,
                AttributeType::Sensitive,
                AttributeType::Extractable,
                AttributeType::NeverExtractable,
                AttributeType::AlwaysSensitive,
                AttributeType::Local,
                AttributeType::Id,
            ],
        )
        .map_err(|_| SealError::Unavailable)?;
    let mut ok = [false; 6];
    let mut id = Vec::new();
    for a in attrs {
        match a {
            Attribute::KeyType(t) => ok[0] = t == KeyType::AES,
            Attribute::Sensitive(b) => ok[1] = b,
            Attribute::Extractable(b) => ok[2] = !b,
            Attribute::NeverExtractable(b) => ok[3] = b,
            Attribute::AlwaysSensitive(b) => ok[4] = b,
            Attribute::Local(b) => ok[5] = b,
            Attribute::Id(v) => id = v,
            _ => {}
        }
    }
    if ok.iter().all(|b| *b) && id.len() == KEY_ID_LEN {
        Ok((*key, id))
    } else {
        // A key that could leave the token is not a seal key.
        Err(SealError::Unavailable)
    }
}

fn gcm(
    session: &Session,
    key: ObjectHandle,
    iv: &[u8; IV_LEN],
    aad: &[u8],
    data: &[u8],
    encrypt: bool,
) -> Result<Vec<u8>, SealError> {
    let mut iv = *iv;
    let params =
        GcmParams::new(&mut iv, aad, TAG_BITS.into()).map_err(|_| SealError::Unavailable)?;
    let mech = Mechanism::AesGcm(params);
    if encrypt {
        session
            .encrypt(&mech, key, data)
            .map_err(|_| SealError::Unavailable)
    } else {
        // A wrapped KEK the token will not open is a refusal of the token,
        // never a reason to look for another key.
        session
            .decrypt(&mech, key, data)
            .map_err(|_| SealError::Unavailable)
    }
}

fn wrap_aad(epoch: u64, key_id: &[u8]) -> Vec<u8> {
    let mut a = WRAP_AAD.to_vec();
    a.extend_from_slice(&epoch.to_le_bytes());
    a.extend_from_slice(key_id);
    a
}

fn private_dir(dir: &Path) -> Result<(), SealError> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir).map_err(|_| SealError::Unavailable)?;
    let mode = fs::metadata(dir)
        .map_err(|_| SealError::Unavailable)?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(SealError::Unavailable);
    }
    Ok(())
}

fn read_wrapped(dir: &Path) -> Result<Wrapped, SealError> {
    let path = dir.join(WRAPPED_KEK_FILE);
    let dmode = fs::metadata(dir)
        .map_err(|_| SealError::Unavailable)?
        .permissions()
        .mode();
    let mut f = File::open(&path).map_err(|_| SealError::Unavailable)?;
    let fmode = f
        .metadata()
        .map_err(|_| SealError::Unavailable)?
        .permissions()
        .mode();
    if dmode & 0o077 != 0 || fmode & 0o077 != 0 {
        return Err(SealError::Unavailable);
    }
    let mut raw = Vec::new();
    (&mut f)
        .take(FILE_LEN as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| SealError::Unavailable)?;
    if raw.len() != FILE_LEN || &raw[..8] != MAGIC {
        return Err(SealError::Unavailable);
    }
    let epoch = u64::from_le_bytes(raw[8..16].try_into().expect("8 bytes"));
    if epoch == 0 {
        return Err(SealError::Unavailable);
    }
    let mut key_id = [0u8; KEY_ID_LEN];
    key_id.copy_from_slice(&raw[16..16 + KEY_ID_LEN]);
    let mut iv = [0u8; IV_LEN];
    iv.copy_from_slice(&raw[16 + KEY_ID_LEN..16 + KEY_ID_LEN + IV_LEN]);
    Ok(Wrapped {
        epoch,
        key_id,
        iv,
        ct: raw[16 + KEY_ID_LEN + IV_LEN..].to_vec(),
    })
}

impl Pkcs11Seal {
    /// Generates the AES-256 wrapping key inside the token (sensitive, never
    /// extractable, labelled `cfg.key_label`), makes a random KEK, has the
    /// token wrap it, and writes the wrapped KEK to `cfg.dir` with epoch 1.
    /// Refuses a label already on the token and a wrapped KEK already on disk.
    pub fn create(cfg: Pkcs11SealConfig) -> Result<Pkcs11Seal, SealError> {
        private_dir(&cfg.dir)?;
        let path = cfg.dir.join(WRAPPED_KEK_FILE);
        if path.exists() {
            return Err(SealError::Unavailable);
        }
        let ctx = load(&cfg.module)?;
        let session = user_session(&ctx, &cfg, true)?;
        let existing = session
            .find_objects(&[Attribute::Label(cfg.key_label.as_bytes().to_vec())])
            .map_err(|_| SealError::Unavailable)?;
        if !existing.is_empty() {
            return Err(SealError::Unavailable);
        }
        let mut key_id = [0u8; KEY_ID_LEN];
        getrandom::fill(&mut key_id).map_err(|_| SealError::Unavailable)?;
        let template = [
            Attribute::Class(ObjectClass::SECRET_KEY),
            Attribute::KeyType(KeyType::AES),
            Attribute::ValueLen((KEY_LEN as u64).into()),
            Attribute::Token(true),
            Attribute::Private(true),
            Attribute::Sensitive(true),
            Attribute::Extractable(false),
            Attribute::Encrypt(true),
            Attribute::Decrypt(true),
            Attribute::Label(cfg.key_label.as_bytes().to_vec()),
            Attribute::Id(key_id.to_vec()),
        ];
        let key = session
            .generate_key(&Mechanism::AesKeyGen, &template)
            .map_err(|_| SealError::Unavailable)?;
        let mut kek = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(&mut kek[..]).map_err(|_| SealError::Unavailable)?;
        let mut iv = [0u8; IV_LEN];
        getrandom::fill(&mut iv).map_err(|_| SealError::Unavailable)?;
        let epoch = 1u64;
        let ct = gcm(
            &session,
            key,
            &iv,
            &wrap_aad(epoch, &key_id),
            &kek[..],
            true,
        )?;
        let mut raw = Vec::with_capacity(FILE_LEN);
        raw.extend_from_slice(MAGIC);
        raw.extend_from_slice(&epoch.to_le_bytes());
        raw.extend_from_slice(&key_id);
        raw.extend_from_slice(&iv);
        raw.extend_from_slice(&ct);
        if raw.len() != FILE_LEN {
            return Err(SealError::Unavailable);
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| SealError::Unavailable)?;
        f.write_all(&raw)
            .and_then(|_| f.sync_all())
            .map_err(|_| SealError::Unavailable)?;
        File::open(&cfg.dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)?;
        drop(session);
        Pkcs11Seal::open(cfg)
    }

    /// Opens an existing backend: loads the module, finds the token and the
    /// one wrapping key, checks that it never left the token and that its
    /// `CKA_ID` is the one the wrapped KEK names, and unwraps once to prove
    /// the pair. Every failure is `Unavailable`, a refused PIN
    /// `AuthorizationDenied`.
    pub fn open(cfg: Pkcs11SealConfig) -> Result<Pkcs11Seal, SealError> {
        let wrapped = read_wrapped(&cfg.dir)?;
        let ctx = load(&cfg.module)?;
        let token_label = cfg.token_label.clone();
        let mut digest = Sha256::new();
        digest.update(b"ccsd-seal-config-v1\0pkcs11-token-wrapped-kek\0");
        digest.update(token_label.as_bytes());
        digest.update([0]);
        digest.update(cfg.key_label.as_bytes());
        digest.update([0]);
        digest.update(wrapped.key_id);
        digest.update(wrapped.epoch.to_le_bytes());
        let seal = Pkcs11Seal {
            ctx,
            cfg,
            wrapped,
            digest: digest.finalize().into(),
        };
        drop(seal.kek()?);
        Ok(seal)
    }

    /// Asks the token to unwrap the KEK. The result lives only for the call.
    fn kek(&self) -> Result<Zeroizing<[u8; KEY_LEN]>, SealError> {
        let session = user_session(&self.ctx, &self.cfg, false)?;
        let (key, id) = token_key(&session, &self.cfg.key_label)?;
        if id != self.wrapped.key_id {
            return Err(SealError::Unavailable);
        }
        let plain = Zeroizing::new(gcm(
            &session,
            key,
            &self.wrapped.iv,
            &wrap_aad(self.wrapped.epoch, &self.wrapped.key_id),
            &self.wrapped.ct,
            false,
        )?);
        if plain.len() != KEY_LEN {
            return Err(SealError::Unavailable);
        }
        let mut kek = Zeroizing::new([0u8; KEY_LEN]);
        kek.copy_from_slice(&plain);
        Ok(kek)
    }

    /// The module and token facts for a run record. Holds no key material.
    pub fn facts(&self) -> Result<TokenFacts, SealError> {
        let i = self
            .ctx
            .get_library_info()
            .map_err(|_| SealError::Unavailable)?;
        let slot = slot_of(&self.ctx, &self.cfg.token_label)?;
        let t = self
            .ctx
            .get_token_info(slot)
            .map_err(|_| SealError::Unavailable)?;
        Ok(TokenFacts {
            module: self.cfg.module.clone(),
            library: format!(
                "{} / {}",
                i.manufacturer_id().trim(),
                i.library_description().trim()
            ),
            library_version: i.library_version().to_string(),
            cryptoki_version: i.cryptoki_version().to_string(),
            slot: slot.id(),
            token_label: t.label().trim_end().to_string(),
            token_model: t.model().trim_end().to_string(),
            token_serial: t.serial_number().trim_end().to_string(),
        })
    }

    /// The directory that holds the wrapped KEK.
    pub fn dir(&self) -> &Path {
        &self.cfg.dir
    }
}

impl SealBackend for Pkcs11Seal {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            name: "pkcs11-token-wrapped-kek",
            profile: PKCS11_SEAL_TIER,
            key_bytes_return_to_process: true,
            resists_host_root: false,
            hardened: false,
        }
    }

    fn config_digest(&self) -> [u8; 32] {
        self.digest
    }

    fn epoch(&self) -> u64 {
        self.wrapped.epoch
    }

    fn seal(&self, key: &[u8], binding: &Binding) -> Result<Vec<u8>, SealError> {
        if key.len() > MAX_PLAINTEXT
            || binding.config_digest != self.digest
            || binding.epoch != self.wrapped.epoch
        {
            return Err(SealError::InvalidBinding);
        }
        let kek = self.kek()?;
        seal_blob(&kek, key, binding)
    }

    fn unseal(
        &self,
        blob: &[u8],
        binding: &Binding,
        _auth: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError> {
        check_blob_shape(blob)?;
        if binding.config_digest != self.digest || binding.epoch != self.wrapped.epoch {
            return Err(SealError::InvalidBinding);
        }
        let kek = self.kek()?;
        open_blob(&kek, blob, binding)
    }

    fn health(&self) -> Health {
        match self.kek() {
            Ok(_) => Health::Ready,
            Err(_) => Health::Unavailable,
        }
    }
}

#[cfg(test)]
#[path = "pkcs11_seal_tests.rs"]
mod tests;
