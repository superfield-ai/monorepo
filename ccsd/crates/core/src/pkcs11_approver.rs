//! The PKCS#11 approver adapter (ADR 0001): an [`Approver`] whose P-256 key is
//! generated inside a PKCS#11 token and signs there with `C_Sign`
//! (`CKM_ECDSA` over the prehashed digest). The private key never leaves the
//! token: [`Pkcs11Approver::open`] refuses a key that is extractable, not
//! sensitive, or was not generated on the token (`CKA_LOCAL`,
//! `CKA_NEVER_EXTRACTABLE`, `CKA_ALWAYS_SENSITIVE`).
//!
//! Tier. The adapter reports [`ApproverTier::Software`] to the roster and the
//! runtime, and its tier label is [`PKCS11_SOFTWARE_TOKEN_TIER`]. It never
//! claims hardware: it cannot tell a hardware token from a software token
//! through PKCS#11 alone, and no hardware token has been qualified. Proven
//! (owner decision of 11 December 2026, `ccsd-m3-hardware-approver-ceremony-optional`):
//! an M-of-N ceremony through this adapter against SoftHSM2, a software token.
//! Not proven: hardware tamper resistance, a separate device per approver,
//! attestation of where a key was generated.
//!
//! The module is loaded at run time from the path the caller names. A path
//! that does not load is [`Pkcs11Fault::Load`], which names the path: there is
//! no fallback to a software approver.

use std::path::{Path, PathBuf};

use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::error::{Error as CkError, RvError};
use cryptoki::mechanism::Mechanism;
use cryptoki::object::{Attribute, AttributeType, KeyType, ObjectClass, ObjectHandle};
use cryptoki::session::{Session, UserType};
use cryptoki::slot::Slot;
use cryptoki::types::AuthPin;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};

use crate::approval::{ApprovalFault, Approver, ApproverTier};

/// The tier label of every approval this adapter signs: a PKCS#11 token whose
/// hardware qualification is not proven. Never "hardware".
pub const PKCS11_SOFTWARE_TOKEN_TIER: &str = "pkcs11-software-token";

/// DER of the named curve P-256 (`prime256v1`, OID 1.2.840.10045.3.1.7), the
/// only `CKA_EC_PARAMS` this adapter accepts.
pub const P256_EC_PARAMS: [u8; 10] = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];

/// Why the adapter could not load, find, enroll or use a token key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pkcs11Fault {
    /// The module at this path did not load or did not initialize.
    Load { path: PathBuf, reason: String },
    /// No initialized token has this label, or more than one has.
    Token { label: String, found: usize },
    /// The PIN was refused or the session did not open.
    Login(String),
    /// No signing key has this label on the token, or more than one has.
    Key { label: String, found: usize },
    /// The key is not a P-256 key held only by the token.
    KeyPolicy(&'static str),
    /// A PKCS#11 call failed.
    Call(String),
}

impl std::fmt::Display for Pkcs11Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pkcs11Fault::Load { path, reason } => {
                write!(f, "pkcs11 module {} did not load: {reason}", path.display())
            }
            Pkcs11Fault::Token { label, found } => {
                write!(
                    f,
                    "pkcs11 token {label:?}: {found} initialized tokens carry this label, want 1"
                )
            }
            Pkcs11Fault::Login(e) => write!(f, "pkcs11 login refused: {e}"),
            Pkcs11Fault::Key { label, found } => {
                write!(
                    f,
                    "pkcs11 key {label:?}: {found} signing keys carry this label, want 1"
                )
            }
            Pkcs11Fault::KeyPolicy(why) => write!(f, "pkcs11 key refused: {why}"),
            Pkcs11Fault::Call(e) => write!(f, "pkcs11 call failed: {e}"),
        }
    }
}

impl std::error::Error for Pkcs11Fault {}

fn call(e: CkError) -> Pkcs11Fault {
    Pkcs11Fault::Call(e.to_string())
}

/// What the module says about itself (`C_GetInfo`), for the run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub path: PathBuf,
    pub manufacturer: String,
    pub description: String,
    /// `major.minor`.
    pub library_version: String,
    pub cryptoki_version: String,
}

/// What a token says about itself (`C_GetTokenInfo`), for the run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRecord {
    pub slot: u64,
    pub label: String,
    pub manufacturer: String,
    pub model: String,
    pub serial: String,
}

/// A loaded and initialized PKCS#11 module.
#[derive(Clone, Debug)]
pub struct Pkcs11Module {
    ctx: Pkcs11,
    path: PathBuf,
}

impl Pkcs11Module {
    /// Loads the module at `path` and initializes it. A module another handle
    /// of this process already initialized is accepted.
    pub fn load(path: &Path) -> Result<Self, Pkcs11Fault> {
        let load = |reason: String| Pkcs11Fault::Load {
            path: path.to_path_buf(),
            reason,
        };
        let ctx = Pkcs11::new(path).map_err(|e| load(e.to_string()))?;
        match ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)) {
            Ok(()) | Err(CkError::Pkcs11(RvError::CryptokiAlreadyInitialized, _)) => {}
            Err(e) => return Err(load(e.to_string())),
        }
        Ok(Pkcs11Module {
            ctx,
            path: path.to_path_buf(),
        })
    }

    pub fn info(&self) -> Result<ModuleInfo, Pkcs11Fault> {
        let i = self.ctx.get_library_info().map_err(call)?;
        Ok(ModuleInfo {
            path: self.path.clone(),
            manufacturer: i.manufacturer_id().trim().to_string(),
            description: i.library_description().trim().to_string(),
            library_version: i.library_version().to_string(),
            cryptoki_version: i.cryptoki_version().to_string(),
        })
    }

    /// The raw context, for token administration (`C_InitToken`) that is not
    /// the approver's job.
    pub fn context(&self) -> &Pkcs11 {
        &self.ctx
    }

    /// The one slot whose initialized token has `label`.
    pub fn slot_of(&self, label: &str) -> Result<Slot, Pkcs11Fault> {
        let mut hits = Vec::new();
        for s in self.ctx.get_slots_with_initialized_token().map_err(call)? {
            let t = self.ctx.get_token_info(s).map_err(call)?;
            if t.label().trim_end() == label {
                hits.push(s);
            }
        }
        match hits.as_slice() {
            [one] => Ok(*one),
            _ => Err(Pkcs11Fault::Token {
                label: label.to_string(),
                found: hits.len(),
            }),
        }
    }

    pub fn token_record(&self, slot: Slot) -> Result<TokenRecord, Pkcs11Fault> {
        let t = self.ctx.get_token_info(slot).map_err(call)?;
        Ok(TokenRecord {
            slot: slot.id(),
            label: t.label().trim_end().to_string(),
            manufacturer: t.manufacturer_id().trim_end().to_string(),
            model: t.model().trim_end().to_string(),
            serial: t.serial_number().trim_end().to_string(),
        })
    }

    fn user_session(
        &self,
        token_label: &str,
        pin: &str,
        rw: bool,
    ) -> Result<(Slot, Session), Pkcs11Fault> {
        let slot = self.slot_of(token_label)?;
        let session = if rw {
            self.ctx.open_rw_session(slot)
        } else {
            self.ctx.open_ro_session(slot)
        }
        .map_err(|e| Pkcs11Fault::Login(e.to_string()))?;
        let pin = AuthPin::new(pin.into());
        match session.login(UserType::User, Some(&pin)) {
            Ok(()) | Err(CkError::Pkcs11(RvError::UserAlreadyLoggedIn, _)) => {}
            Err(e) => return Err(Pkcs11Fault::Login(e.to_string())),
        }
        Ok((slot, session))
    }

    /// Generates a P-256 signing key pair inside the token labelled
    /// `token_label`, under `key_label`, and returns the public key to enroll
    /// on the roster. The private key is generated sensitive and not
    /// extractable, so it never leaves the token. A label already in use is
    /// refused.
    pub fn generate_key(
        &self,
        token_label: &str,
        key_label: &str,
        pin: &str,
    ) -> Result<[u8; 65], Pkcs11Fault> {
        let (_, session) = self.user_session(token_label, pin, true)?;
        let existing = session
            .find_objects(&[Attribute::Label(key_label.as_bytes().to_vec())])
            .map_err(call)?;
        if !existing.is_empty() {
            return Err(Pkcs11Fault::Key {
                label: key_label.to_string(),
                found: existing.len(),
            });
        }
        let id = key_label.as_bytes().to_vec();
        let public_template = [
            Attribute::Token(true),
            Attribute::Private(false),
            Attribute::Verify(true),
            Attribute::EcParams(P256_EC_PARAMS.to_vec()),
            Attribute::Label(key_label.as_bytes().to_vec()),
            Attribute::Id(id.clone()),
        ];
        let private_template = [
            Attribute::Token(true),
            Attribute::Private(true),
            Attribute::Sensitive(true),
            Attribute::Extractable(false),
            Attribute::Sign(true),
            Attribute::Label(key_label.as_bytes().to_vec()),
            Attribute::Id(id),
        ];
        let (public, _) = session
            .generate_key_pair(
                &Mechanism::EccKeyPairGen,
                &public_template,
                &private_template,
            )
            .map_err(call)?;
        read_public(&session, public)
    }
}

/// The SEC1 point of a public key object.
fn read_public(session: &Session, public: ObjectHandle) -> Result<[u8; 65], Pkcs11Fault> {
    let attrs = session
        .get_attributes(public, &[AttributeType::EcParams, AttributeType::EcPoint])
        .map_err(call)?;
    let mut params = None;
    let mut point = None;
    for a in attrs {
        match a {
            Attribute::EcParams(p) => params = Some(p),
            Attribute::EcPoint(p) => point = Some(p),
            _ => {}
        }
    }
    if params.as_deref() != Some(&P256_EC_PARAMS[..]) {
        return Err(Pkcs11Fault::KeyPolicy("not a P-256 key"));
    }
    ec_point_from_der(&point.ok_or(Pkcs11Fault::KeyPolicy("no public point"))?)
}

/// `CKA_EC_POINT` is the DER OCTET STRING of the SEC1 uncompressed point
/// (PKCS#11 2.40 section 2.3.3). Some modules return the bare point: both are
/// read, and the point must parse as P-256.
pub fn ec_point_from_der(raw: &[u8]) -> Result<[u8; 65], Pkcs11Fault> {
    let bare = match raw {
        [0x04, 0x41, rest @ ..] if rest.len() == 65 => rest,
        [0x04, rest @ ..] if rest.len() == 64 => raw,
        _ => {
            return Err(Pkcs11Fault::KeyPolicy(
                "public point is not a P-256 SEC1 point",
            ))
        }
    };
    VerifyingKey::from_sec1_bytes(bare)
        .map_err(|_| Pkcs11Fault::KeyPolicy("public point is not on P-256"))?;
    let mut o = [0u8; 65];
    o.copy_from_slice(bare);
    Ok(o)
}

/// A 64-byte `r || s` from the token, verified against the enrolled public
/// key and put in low-S form as [`crate::approval::verify_bundle`] requires.
pub fn normalize_token_signature(
    raw: &[u8],
    public: &[u8; 65],
    digest: &[u8; 32],
) -> Result<[u8; 64], ApprovalFault> {
    let sig = Signature::from_slice(raw).map_err(|_| ApprovalFault::BadSignature)?;
    let vk = VerifyingKey::from_sec1_bytes(public).map_err(|_| ApprovalFault::BadSignature)?;
    vk.verify_prehash(digest, &sig)
        .map_err(|_| ApprovalFault::BadSignature)?;
    let mut o = [0u8; 64];
    o.copy_from_slice(&sig.normalize_s().to_bytes());
    Ok(o)
}

/// An approver whose key is a P-256 key generated inside a PKCS#11 token. It
/// holds a logged-in session to that token for its lifetime.
pub struct Pkcs11Approver {
    id: String,
    session: Session,
    key: ObjectHandle,
    public: [u8; 65],
    token: TokenRecord,
}

impl Pkcs11Approver {
    /// Logs in to the token labelled `token_label` and finds the one signing
    /// key labelled `key_label`. The key must be a P-256 private key that was
    /// generated on the token and can never leave it. The public half is read
    /// from the token's public key object with the same `CKA_ID`, and one
    /// signature is made and checked against it before the approver is used.
    pub fn open(
        module: &Pkcs11Module,
        approver_id: &str,
        token_label: &str,
        key_label: &str,
        pin: &str,
    ) -> Result<Self, Pkcs11Fault> {
        let (slot, session) = module.user_session(token_label, pin, false)?;
        let label = Attribute::Label(key_label.as_bytes().to_vec());
        let keys = session
            .find_objects(&[
                Attribute::Class(ObjectClass::PRIVATE_KEY),
                Attribute::KeyType(KeyType::EC),
                label.clone(),
            ])
            .map_err(call)?;
        let [key] = keys.as_slice() else {
            return Err(Pkcs11Fault::Key {
                label: key_label.to_string(),
                found: keys.len(),
            });
        };
        let key = *key;
        let attrs = session
            .get_attributes(
                key,
                &[
                    AttributeType::Sign,
                    AttributeType::Sensitive,
                    AttributeType::Extractable,
                    AttributeType::AlwaysSensitive,
                    AttributeType::NeverExtractable,
                    AttributeType::Local,
                    AttributeType::EcParams,
                    AttributeType::Id,
                ],
            )
            .map_err(call)?;
        check_private_attributes(&attrs)?;
        let id = attrs
            .iter()
            .find_map(|a| match a {
                Attribute::Id(v) => Some(v.clone()),
                _ => None,
            })
            .ok_or(Pkcs11Fault::KeyPolicy("private key has no CKA_ID"))?;
        let publics = session
            .find_objects(&[
                Attribute::Class(ObjectClass::PUBLIC_KEY),
                Attribute::KeyType(KeyType::EC),
                Attribute::Id(id),
            ])
            .map_err(call)?;
        let [public_obj] = publics.as_slice() else {
            return Err(Pkcs11Fault::KeyPolicy(
                "not exactly one public key shares the private key's CKA_ID",
            ));
        };
        let public = read_public(&session, *public_obj)?;
        let token = module.token_record(slot)?;
        let me = Pkcs11Approver {
            id: approver_id.to_string(),
            session,
            key,
            public,
            token,
        };
        // The public key read is the private key's pair: one signature proves it.
        let probe = crate::approval::hash(b"ccsd-pkcs11-approver-open-probe");
        me.sign_digest(&probe).map_err(|_| {
            Pkcs11Fault::KeyPolicy(
                "the token's public key does not verify its private key's signature",
            )
        })?;
        Ok(me)
    }

    /// The token this approver signs with, for the run record.
    pub fn token(&self) -> &TokenRecord {
        &self.token
    }
}

/// A key this adapter accepts: signs, sensitive, not extractable, always
/// sensitive, never extractable, generated on the token, P-256.
pub fn check_private_attributes(attrs: &[Attribute]) -> Result<(), Pkcs11Fault> {
    let flag = |want: AttributeType| {
        attrs.iter().find_map(|a| match (a, want) {
            (Attribute::Sign(v), AttributeType::Sign)
            | (Attribute::Sensitive(v), AttributeType::Sensitive)
            | (Attribute::Extractable(v), AttributeType::Extractable)
            | (Attribute::AlwaysSensitive(v), AttributeType::AlwaysSensitive)
            | (Attribute::NeverExtractable(v), AttributeType::NeverExtractable)
            | (Attribute::Local(v), AttributeType::Local) => Some(*v),
            _ => None,
        })
    };
    if flag(AttributeType::Sign) != Some(true) {
        return Err(Pkcs11Fault::KeyPolicy("key may not sign"));
    }
    if flag(AttributeType::Extractable) != Some(false)
        || flag(AttributeType::NeverExtractable) != Some(true)
    {
        return Err(Pkcs11Fault::KeyPolicy("key is or was extractable"));
    }
    if flag(AttributeType::Sensitive) != Some(true)
        || flag(AttributeType::AlwaysSensitive) != Some(true)
    {
        return Err(Pkcs11Fault::KeyPolicy("key is or was not sensitive"));
    }
    if flag(AttributeType::Local) != Some(true) {
        return Err(Pkcs11Fault::KeyPolicy("key was not generated on the token"));
    }
    let params = attrs.iter().find_map(|a| match a {
        Attribute::EcParams(p) => Some(p.as_slice()),
        _ => None,
    });
    if params != Some(&P256_EC_PARAMS[..]) {
        return Err(Pkcs11Fault::KeyPolicy("not a P-256 key"));
    }
    Ok(())
}

impl Approver for Pkcs11Approver {
    fn approver_id(&self) -> &str {
        &self.id
    }
    fn public_key(&self) -> [u8; 65] {
        self.public
    }
    fn tier(&self) -> ApproverTier {
        ApproverTier::Software
    }
    fn tier_label(&self) -> &'static str {
        PKCS11_SOFTWARE_TOKEN_TIER
    }
    /// `C_Sign` with `CKM_ECDSA` over the 32-byte digest, inside the token.
    fn sign_digest(&self, digest: &[u8; 32]) -> Result<[u8; 64], ApprovalFault> {
        let raw = self
            .session
            .sign(&Mechanism::Ecdsa, self.key, digest)
            .map_err(|_| ApprovalFault::BadSignature)?;
        normalize_token_signature(&raw, &self.public, digest)
    }
}

#[cfg(test)]
#[path = "pkcs11_approver_tests.rs"]
mod tests;
