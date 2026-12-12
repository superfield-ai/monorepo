//! The seal backend contract of ADR 0005 and its software development backend.
//!
//! A [`SealBackend`] wraps a key under a binding. The binding names the store,
//! the store incarnation, the key, the key epoch and the backend
//! configuration, and it is authenticated data of every blob. A blob wrapped
//! for one binding therefore never opens under another: a backup restored into
//! a later store incarnation cannot reuse a wrapped key from an earlier one.
//!
//! [`SoftwareSeal`] is the software backend ("software-sealed development").
//! Its key encryption key (KEK) is a file protected only by file permissions,
//! so a user or root who can read both the KEK and the vault can open every
//! secret. It says so in its [`Capabilities`]. Nothing here is a hardened or
//! operator-seal claim, and there is no fallback to another backend. The
//! operator seal service keeps its own KEK in this format, in its own
//! directory (ADR 0022). As the seal of a `ccsd` store it is retired (feature
//! `ccsd-software-seal-retired`): `ccsd` opens it only for the one-way exit
//! `--migrate-from-software-kek`, or in a `test-software-seal` build.
//!
//! The AEAD is XChaCha20-Poly1305 from the RustCrypto `chacha20poly1305`
//! crate with a fresh random 192-bit nonce per blob. Key material lives in
//! [`Zeroizing`] buffers and is wiped on drop. Nothing in this module logs or
//! formats a key, and error values carry no key or blob bytes.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::codec;

/// Length of a wrapped key's plaintext and of the KEK.
pub const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const BLOB_VERSION: u8 = 1;
/// A blob is `version || binding hash || nonce || ciphertext || tag`.
const HEADER_LEN: usize = 1 + 32 + NONCE_LEN;
/// Longest plaintext a blob may wrap. Bounds every allocation on unseal.
pub const MAX_PLAINTEXT: usize = 1 << 20;
const AAD_DOMAIN: &[u8] = b"ccsd-seal-blob-v1\0";
const KEK_MAGIC: &[u8; 8] = b"CCSDKEK1";
pub(crate) const KEK_FILE: &str = "software.kek";
/// A staged next-epoch KEK: created by a KEK rotation, promoted only once the
/// journal commits the vault rewrapped under it (ADR 0026).
pub(crate) const KEK_NEXT_FILE: &str = "software.kek.next";
/// The superseded KEK, kept for the recovery window until a restore drill.
pub(crate) const KEK_RETIRED_FILE: &str = "software.kek.retired";

/// What a blob is bound to. Every field is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub store_id: [u8; 16],
    /// ADR 0010: which life of the store. Increments on every restore.
    pub store_incarnation: u64,
    pub key_id: [u8; 16],
    /// The epoch of the wrapping key.
    pub epoch: u64,
    /// Digest of the backend configuration, from [`SealBackend::config_digest`].
    pub config_digest: [u8; 32],
}

impl Binding {
    fn bytes(&self) -> Vec<u8> {
        codec::encode(&codec::array(vec![
            codec::bytes(&self.store_id),
            codec::uint(self.store_incarnation),
            codec::bytes(&self.key_id),
            codec::uint(self.epoch),
            codec::bytes(&self.config_digest),
        ]))
    }

    fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(AAD_DOMAIN);
        h.update(self.bytes());
        h.finalize().into()
    }

    fn aad(&self) -> Vec<u8> {
        let mut aad = AAD_DOMAIN.to_vec();
        aad.extend_from_slice(&self.bytes());
        aad
    }
}

/// Why a seal or unseal failed. No variant carries key or blob bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    /// The backend cannot run: key missing, unreadable or insecure, or the
    /// system random source failed.
    Unavailable,
    /// The caller is not authorized to unseal.
    AuthorizationDenied,
    /// The blob is bound to something other than the presented binding.
    InvalidBinding,
    /// Malformed, truncated or modified blob.
    CorruptBlob,
    /// The operator seal service already holds an unrevoked instance for this
    /// store at this incarnation or a later one (ADR 0022).
    DuplicateEnrollment,
    /// The process behind the seal socket is not the configured service: its
    /// kernel peer UID differs from the expected service UID, or it could not
    /// prove the pinned service key (ADR 0038). Nothing was sent to it.
    ServiceNotAuthenticated,
    /// The service's own KEK rotation cannot promote: an unrevoked instance has
    /// not rewrapped its vault to the staged KEK (ADR 0037).
    RotationIncomplete,
    /// No staged KEK, or a rotation step that does not fit the service's state
    /// (a stage while the retired KEK is not erased, an erase with nothing
    /// retired). Service-local, ADR 0037.
    RotationState,
}

/// The profile label of the software KEK backend (`SoftwareSeal`). `ccsd`
/// names it on a `--migrate-from-software-kek` or `--test-software-seal`
/// start.
pub const SOFTWARE_PROFILE: &str = "software-sealed-development";

/// What a backend is and does not do (ADR 0005: "state whether key bytes
/// return to process memory").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub name: &'static str,
    /// The honest label of the profile. Never "hardened".
    pub profile: &'static str,
    /// Unwrapped key bytes enter this process's memory.
    pub key_bytes_return_to_process: bool,
    /// Protection against a reader of both the KEK and the ciphertext.
    pub resists_host_root: bool,
    /// Whether the profile may be claimed as hardened. Always false here.
    pub hardened: bool,
}

/// Proof that the caller is core itself. Only this crate can make one, so a
/// future caller outside core cannot unseal.
#[derive(Debug)]
pub struct UnsealAuth(());

impl UnsealAuth {
    pub(crate) fn core() -> UnsealAuth {
        UnsealAuth(())
    }
}

/// Health of a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ready,
    Unavailable,
}

/// The contract of ADR 0005.
pub trait SealBackend {
    fn capabilities(&self) -> Capabilities;
    fn config_digest(&self) -> [u8; 32];
    /// The epoch of the current wrapping key.
    fn epoch(&self) -> u64;
    fn seal(&self, key: &[u8], binding: &Binding) -> Result<Vec<u8>, SealError>;
    fn unseal(
        &self,
        blob: &[u8],
        binding: &Binding,
        auth: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError>;
    fn health(&self) -> Health;
}

/// A backend core holds behind a pointer: the software seal or the operator
/// seal service client. Core never falls back from one to the other.
pub type DynSeal = Box<dyn SealBackend + Send>;

impl SealBackend for DynSeal {
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn config_digest(&self) -> [u8; 32] {
        (**self).config_digest()
    }
    fn epoch(&self) -> u64 {
        (**self).epoch()
    }
    fn seal(&self, key: &[u8], binding: &Binding) -> Result<Vec<u8>, SealError> {
        (**self).seal(key, binding)
    }
    fn unseal(
        &self,
        blob: &[u8],
        binding: &Binding,
        auth: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError> {
        (**self).unseal(blob, binding, auth)
    }
    fn health(&self) -> Health {
        (**self).health()
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only defeat switch: authenticate no binding at all. Shows what the
    /// binding prevents. Never compiled into a non-test build.
    pub(crate) static DEFEAT_BINDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn defeat_binding() -> bool {
    #[cfg(test)]
    {
        DEFEAT_BINDING.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// The development backend: a KEK in a file the core owns.
pub struct SoftwareSeal {
    kek: Zeroizing<[u8; KEY_LEN]>,
    epoch: u64,
    path: PathBuf,
}

impl std::fmt::Debug for SoftwareSeal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoftwareSeal")
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// Zero-fills, syncs and removes a key file. Best effort on a copy-on-write
/// disk: the overwrite is not a guarantee against forensic recovery. Errors
/// when the file is still there afterwards, or the removal was not synced, so
/// a caller never reports a KEK erased that a backup could still open (review
/// of 11 December 2026, finding S2). A missing file is erased.
fn erase_file(path: &Path) -> std::io::Result<()> {
    if let Ok(mut f) = OpenOptions::new().write(true).open(path) {
        let zeros = [0u8; 8 + 8 + KEY_LEN];
        let _ = f.write_all(&zeros).and_then(|_| f.sync_all());
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::other("key file still present after erase"));
    }
    match path.parent() {
        Some(d) => File::open(d).and_then(|d| d.sync_all()),
        None => Ok(()),
    }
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
    // Fail closed on a directory anyone else can enter or list.
    if mode & 0o077 != 0 {
        return Err(SealError::Unavailable);
    }
    Ok(())
}

impl SoftwareSeal {
    /// Creates a new KEK in `dir` (mode 0700) with epoch 1. Fails if one exists.
    pub fn create(dir: &Path) -> Result<SoftwareSeal, SealError> {
        SoftwareSeal::create_named(dir, KEK_FILE, 1)
    }

    fn create_named(dir: &Path, name: &str, epoch: u64) -> Result<SoftwareSeal, SealError> {
        private_dir(dir)?;
        let path = dir.join(name);
        let mut kek = Zeroizing::new([0u8; KEY_LEN]);
        getrandom::fill(&mut kek[..]).map_err(|_| SealError::Unavailable)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| SealError::Unavailable)?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(8 + 8 + KEY_LEN));
        bytes.extend_from_slice(KEK_MAGIC);
        bytes.extend_from_slice(&epoch.to_le_bytes());
        bytes.extend_from_slice(&kek[..]);
        let wrote = file.write_all(&bytes).and_then(|_| file.sync_all());
        if wrote.is_err() {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(SealError::Unavailable);
        }
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)?;
        Ok(SoftwareSeal { kek, epoch, path })
    }

    /// Opens the KEK in `dir`. Refuses a KEK file or directory that any other
    /// user can read, a wrong size, or a wrong magic.
    pub fn open(dir: &Path) -> Result<SoftwareSeal, SealError> {
        SoftwareSeal::open_named(dir, KEK_FILE)
    }

    fn open_named(dir: &Path, name: &str) -> Result<SoftwareSeal, SealError> {
        let path = dir.join(name);
        let dmode = fs::metadata(dir)
            .map_err(|_| SealError::Unavailable)?
            .permissions()
            .mode();
        let mut file = File::open(&path).map_err(|_| SealError::Unavailable)?;
        let fmode = file
            .metadata()
            .map_err(|_| SealError::Unavailable)?
            .permissions()
            .mode();
        if dmode & 0o077 != 0 || fmode & 0o077 != 0 {
            return Err(SealError::Unavailable);
        }
        let mut raw = Zeroizing::new(Vec::new());
        (&mut file)
            .take(1024)
            .read_to_end(&mut raw)
            .map_err(|_| SealError::Unavailable)?;
        if raw.len() != 8 + 8 + KEY_LEN || &raw[..8] != KEK_MAGIC {
            return Err(SealError::Unavailable);
        }
        let epoch = u64::from_le_bytes(raw[8..16].try_into().expect("8 bytes"));
        if epoch == 0 {
            return Err(SealError::Unavailable);
        }
        let mut kek = Zeroizing::new([0u8; KEY_LEN]);
        kek.copy_from_slice(&raw[16..]);
        Ok(SoftwareSeal { kek, epoch, path })
    }

    /// Whether a KEK file exists in `dir`.
    pub fn exists(dir: &Path) -> bool {
        dir.join(KEK_FILE).exists()
    }

    /// Stages the next KEK of a rotation: random, epoch one above this one, in
    /// its own file. It seals nothing until [`SoftwareSeal::promote_next`].
    pub(crate) fn create_next(&self) -> Result<SoftwareSeal, SealError> {
        let dir = self.path.parent().ok_or(SealError::Unavailable)?;
        let epoch = self.epoch.checked_add(1).ok_or(SealError::Unavailable)?;
        SoftwareSeal::create_named(dir, KEK_NEXT_FILE, epoch)
    }

    pub(crate) fn open_next(dir: &Path) -> Result<SoftwareSeal, SealError> {
        SoftwareSeal::open_named(dir, KEK_NEXT_FILE)
    }

    pub(crate) fn open_retired(dir: &Path) -> Result<SoftwareSeal, SealError> {
        SoftwareSeal::open_named(dir, KEK_RETIRED_FILE)
    }

    pub(crate) fn has_next(dir: &Path) -> bool {
        dir.join(KEK_NEXT_FILE).exists()
    }

    /// A staged KEK file that is not whole. `create_named` makes the file and
    /// then writes and syncs it, and the rewrap starts only after that sync,
    /// so a file of the wrong size was cut by a crash before any commit could
    /// have used it.
    pub(crate) fn next_is_partial(dir: &Path) -> bool {
        fs::metadata(dir.join(KEK_NEXT_FILE))
            .map(|m| m.len() != (8 + 8 + KEY_LEN) as u64)
            .unwrap_or(false)
    }

    pub(crate) fn has_retired(dir: &Path) -> bool {
        dir.join(KEK_RETIRED_FILE).exists()
    }

    /// Makes the staged KEK the KEK and keeps the old one as the retired KEK.
    /// Each step is one rename, so a crash between them is finished by calling
    /// this again. A no-op when nothing is staged.
    pub(crate) fn promote_next(dir: &Path) -> Result<(), SealError> {
        let (kek, next, retired) = (
            dir.join(KEK_FILE),
            dir.join(KEK_NEXT_FILE),
            dir.join(KEK_RETIRED_FILE),
        );
        if !next.exists() {
            return Ok(());
        }
        if kek.exists() {
            if retired.exists() {
                return Err(SealError::Unavailable);
            }
            fs::rename(&kek, &retired).map_err(|_| SealError::Unavailable)?;
        }
        fs::rename(&next, &kek).map_err(|_| SealError::Unavailable)?;
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)
    }

    /// Removes a staged KEK that no committed vault uses.
    pub(crate) fn discard_next(dir: &Path) {
        let _ = erase_file(&dir.join(KEK_NEXT_FILE));
    }

    /// Overwrites and removes the retired KEK. Missing is fine. Errors when
    /// the file survives.
    pub(crate) fn erase_retired(dir: &Path) -> Result<(), SealError> {
        erase_file(&dir.join(KEK_RETIRED_FILE)).map_err(|_| SealError::Unavailable)
    }

    /// Overwrites and removes the KEK file itself (a migration to another
    /// backend leaves it as the retired material). Errors when it survives.
    pub(crate) fn erase_current(dir: &Path) -> Result<(), SealError> {
        erase_file(&dir.join(KEK_FILE)).map_err(|_| SealError::Unavailable)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl SealBackend for SoftwareSeal {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            name: "software-kek-file",
            profile: SOFTWARE_PROFILE,
            key_bytes_return_to_process: true,
            resists_host_root: false,
            hardened: false,
        }
    }

    fn config_digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"ccsd-seal-config-v1\0software-kek-file\0");
        h.update(self.epoch.to_le_bytes());
        h.finalize().into()
    }

    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn seal(&self, key: &[u8], binding: &Binding) -> Result<Vec<u8>, SealError> {
        if key.len() > MAX_PLAINTEXT
            || binding.config_digest != self.config_digest()
            || binding.epoch != self.epoch
        {
            return Err(SealError::InvalidBinding);
        }
        seal_blob(&self.kek, key, binding)
    }

    fn unseal(
        &self,
        blob: &[u8],
        binding: &Binding,
        _auth: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError> {
        check_blob_shape(blob)?;
        if binding.config_digest != self.config_digest() || binding.epoch != self.epoch {
            return Err(SealError::InvalidBinding);
        }
        open_blob(&self.kek, blob, binding)
    }

    fn health(&self) -> Health {
        if self.path.exists() {
            Health::Ready
        } else {
            Health::Unavailable
        }
    }
}

/// Wraps `key` under `kek` for `binding`: `version || binding hash || nonce
/// || ciphertext || tag`. The caller has checked the epoch, the configuration
/// digest and the length. Shared by every backend that holds a KEK in memory
/// while it works ([`SoftwareSeal`], `crate::pkcs11_seal::Pkcs11Seal`).
pub(crate) fn seal_blob(
    kek: &[u8; KEY_LEN],
    key: &[u8],
    binding: &Binding,
) -> Result<Vec<u8>, SealError> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| SealError::Unavailable)?;
    let cipher = XChaCha20Poly1305::new((&kek[..]).into());
    let aad = if defeat_binding() {
        Vec::new()
    } else {
        binding.aad()
    };
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: key,
                aad: &aad,
            },
        )
        .map_err(|_| SealError::Unavailable)?;
    let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
    out.push(BLOB_VERSION);
    out.extend_from_slice(&binding.hash());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Refuses a blob whose length or version is wrong before any key is used.
pub(crate) fn check_blob_shape(blob: &[u8]) -> Result<(), SealError> {
    if blob.len() < HEADER_LEN + TAG_LEN
        || blob.len() > HEADER_LEN + MAX_PLAINTEXT + TAG_LEN
        || blob[0] != BLOB_VERSION
    {
        return Err(SealError::CorruptBlob);
    }
    Ok(())
}

/// Opens a blob made by [`seal_blob`] under `kek` for `binding`.
pub(crate) fn open_blob(
    kek: &[u8; KEY_LEN],
    blob: &[u8],
    binding: &Binding,
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    check_blob_shape(blob)?;
    if !defeat_binding() && blob[1..33] != binding.hash() {
        return Err(SealError::InvalidBinding);
    }
    let nonce = &blob[33..HEADER_LEN];
    let cipher = XChaCha20Poly1305::new((&kek[..]).into());
    let aad = if defeat_binding() {
        Vec::new()
    } else {
        binding.aad()
    };
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: &blob[HEADER_LEN..],
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SealError::CorruptBlob)
}

/// An AEAD key built for one entry. Exposed to the vault only.
pub(crate) fn aead_encrypt(
    key: &[u8; KEY_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<([u8; NONCE_LEN], Vec<u8>), SealError> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| SealError::Unavailable)?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let aad = if defeat_binding() { &[][..] } else { aad };
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| SealError::Unavailable)?;
    Ok((nonce, ct))
}

pub(crate) fn aead_decrypt(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let aad = if defeat_binding() { &[][..] } else { aad };
    cipher
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SealError::CorruptBlob)
}

pub(crate) const AEAD_NONCE_LEN: usize = NONCE_LEN;

#[cfg(test)]
mod tests {
    use super::*;

    /// A retired KEK that cannot be removed is reported, never claimed erased.
    #[test]
    fn an_erase_that_leaves_the_key_file_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kek");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(KEK_RETIRED_FILE), [1u8; 48]).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let r = SoftwareSeal::erase_retired(&dir);
        let left = SoftwareSeal::has_retired(&dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(left, "the directory is read-only, so the file stays");
        assert_eq!(r, Err(SealError::Unavailable));
        assert_eq!(SoftwareSeal::erase_retired(&dir), Ok(()));
        assert!(!SoftwareSeal::has_retired(&dir));
        assert_eq!(
            SoftwareSeal::erase_retired(&dir),
            Ok(()),
            "missing is erased"
        );
    }

    fn seal() -> (tempfile::TempDir, SoftwareSeal) {
        let d = tempfile::tempdir().unwrap();
        let s = SoftwareSeal::create(&d.path().join("kek")).unwrap();
        (d, s)
    }

    fn binding(s: &SoftwareSeal) -> Binding {
        Binding {
            store_id: [1; 16],
            store_incarnation: 1,
            key_id: [2; 16],
            epoch: s.epoch(),
            config_digest: s.config_digest(),
        }
    }

    #[test]
    fn roundtrip_and_honest_capabilities() {
        let (_d, s) = seal();
        let b = binding(&s);
        let blob = s.seal(b"0123456789abcdef0123456789abcdef", &b).unwrap();
        let out = s.unseal(&blob, &b, &UnsealAuth::core()).unwrap();
        assert_eq!(&out[..], b"0123456789abcdef0123456789abcdef");
        let c = s.capabilities();
        assert!(!c.hardened && !c.resists_host_root && c.key_bytes_return_to_process);
        assert_eq!(c.profile, "software-sealed-development");
        assert_eq!(s.health(), Health::Ready);
        assert!(!format!("{s:?}").contains("kek"));
    }

    #[test]
    fn every_binding_field_is_authenticated() {
        let (_d, s) = seal();
        let b = binding(&s);
        let blob = s.seal(b"key", &b).unwrap();
        let mut variants = Vec::new();
        let mut x = b;
        x.store_id[0] ^= 1;
        variants.push(x);
        let mut x = b;
        x.store_incarnation += 1;
        variants.push(x);
        let mut x = b;
        x.key_id[0] ^= 1;
        variants.push(x);
        for v in variants {
            assert_eq!(
                s.unseal(&blob, &v, &UnsealAuth::core()),
                Err(SealError::InvalidBinding)
            );
        }
        let mut x = b;
        x.epoch += 1;
        assert_eq!(
            s.unseal(&blob, &x, &UnsealAuth::core()),
            Err(SealError::InvalidBinding)
        );
        let mut x = b;
        x.config_digest[0] ^= 1;
        assert_eq!(
            s.unseal(&blob, &x, &UnsealAuth::core()),
            Err(SealError::InvalidBinding)
        );
        assert_eq!(s.seal(b"k", &x), Err(SealError::InvalidBinding));
    }

    #[test]
    fn every_bit_flip_truncation_and_extension_is_refused() {
        let (_d, s) = seal();
        let b = binding(&s);
        let blob = s.seal(b"a wrapped data key", &b).unwrap();
        for i in 0..blob.len() {
            let mut bad = blob.clone();
            bad[i] ^= 0x80;
            assert!(s.unseal(&bad, &b, &UnsealAuth::core()).is_err(), "byte {i}");
        }
        for n in 0..blob.len() {
            assert!(s.unseal(&blob[..n], &b, &UnsealAuth::core()).is_err());
        }
        let mut longer = blob.clone();
        longer.push(0);
        assert_eq!(
            s.unseal(&longer, &b, &UnsealAuth::core()),
            Err(SealError::CorruptBlob)
        );
    }

    #[test]
    fn nonces_never_repeat() {
        let (_d, s) = seal();
        let b = binding(&s);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2000 {
            let blob = s.seal(b"same plaintext", &b).unwrap();
            assert!(seen.insert(blob[33..HEADER_LEN].to_vec()));
        }
    }

    #[test]
    fn a_different_kek_cannot_open() {
        let (_d1, s1) = seal();
        let (_d2, s2) = seal();
        let b1 = binding(&s1);
        let blob = s1.seal(b"key", &b1).unwrap();
        assert_eq!(
            s2.unseal(&blob, &b1, &UnsealAuth::core()),
            Err(SealError::CorruptBlob)
        );
    }

    #[test]
    fn kek_file_rules() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kek");
        let s = SoftwareSeal::create(&dir).unwrap();
        assert!(SoftwareSeal::create(&dir).is_err(), "never overwrite a KEK");
        drop(s);
        assert_eq!(SoftwareSeal::open(&dir).unwrap().epoch(), 1);
        // A directory others can enter is refused at creation.
        let open_dir = d.path().join("open");
        fs::create_dir(&open_dir).unwrap();
        fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(SoftwareSeal::create(&open_dir).is_err());
        assert!(SoftwareSeal::open(&d.path().join("missing")).is_err());
    }
}
