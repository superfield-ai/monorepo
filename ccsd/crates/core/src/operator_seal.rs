//! The operator seal backend, local profile (ADR 0022, ADR 0005).
//!
//! The key encryption key (KEK) lives in a separate seal-service process, in a
//! directory core does not use and does not hold open. Core wraps and unwraps
//! data keys through the [`SealBackend`] trait ([`OperatorSeal`]), over a Unix
//! socket, through a [`Transport`]. The service wraps and unwraps only for a
//! registered instance identity that is bound to one store ID and one store
//! incarnation. A binding can be revoked, and it can be rebound to a later
//! incarnation, which is what the fencing evidence of ADR 0010 needs. A revoked
//! binding is stored in the service's directory and stays revoked across a
//! restart.
//!
//! What this is not. The profile is `operator-seal-local`. Unwrapped key bytes
//! come back to core's memory, and the service runs on the same host (here the
//! same UID in the tests), so it does not resist a host root and
//! `hardened` is false. A real host or hardware seal is an adapter behind the
//! same trait and is not built (owner decision of 15 November 2026,
//! `docs/engineering-strategy.md` section 4, "Optional external items"). When
//! the service is down, [`OperatorSeal::health`] is `Unavailable` and every
//! seal and unseal fails. There is no fallback to a local key.
//!
//! Wire: a request is a 4-byte big-endian length and a canonical CBOR array
//! `[op, instance, ...args]`. A response is a length and `[status, ...]`.
//! Status 0 is success. Statuses 1 to 4 are the [`SealError`] variants.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ciborium::Value;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::codec::{self, Fields};
use crate::seal::{
    Binding, Capabilities, Health, SealBackend, SealError, SoftwareSeal, UnsealAuth, MAX_PLAINTEXT,
};

/// The profile label the capabilities carry.
pub const PROFILE: &str = "operator-seal-local";
/// Core's file holding its registered instance identity, in the store directory.
pub const INSTANCE_FILE: &str = "seal-instance";
const REGISTRY_FILE: &str = "registry.cbor";
/// The registry before a save, kept until the save is durable (finding L6).
const REGISTRY_PREV_FILE: &str = "registry.cbor.prev";
const MAX_FRAME: usize = MAX_PLAINTEXT + 4096;
/// How long the client waits for a reply the service gives without writing to
/// its disk, and how long the service waits for a request and for its reply to
/// be taken.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the client waits for a reply the service gives only once a write of
/// its own is on disk ([`writes_first`]), so a slow disk delays that answer
/// instead of refusing it. An expiry is `Unavailable`, as at [`IO_TIMEOUT`]
/// (`ccsd/docs/testing-design.md`, "Time bounds under disk stall").
const DURABLE_TIMEOUT: Duration = Duration::from_secs(30);

const OP_INFO: u8 = 1;
pub(crate) const OP_REGISTER: u8 = 2;
const OP_REBIND: u8 = 3;
const OP_REVOKE: u8 = 4;
const OP_SEAL: u8 = 5;
const OP_UNSEAL: u8 = 6;
const OP_PING: u8 = 7;
const OP_REGISTER_RESTORE: u8 = 8;
/// The service proves its pinned key over a fresh nonce (ADR 0038).
const OP_HELLO: u8 = 14;
const SERVICE_KEY_FILE: &str = "service.key";
const HELLO_CONTEXT: &[u8] = b"ccsd-seal-hello-v1\0";
// The service's own KEK rotation (ADR 0037). Operator steps: stage, promote,
// erase the retired KEK, read the status. Core's step: mark one instance.
const OP_STAGE: u8 = 9;
pub(crate) const OP_MARK: u8 = 10;
const OP_PROMOTE: u8 = 11;
const OP_ERASE_RETIRED: u8 = 12;
const OP_STATUS: u8 = 13;

/// Whether the service writes to its disk before it answers `op`.
fn writes_first(op: u8) -> bool {
    matches!(
        op,
        OP_REGISTER
            | OP_REBIND
            | OP_REVOKE
            | OP_REGISTER_RESTORE
            | OP_STAGE
            | OP_MARK
            | OP_PROMOTE
            | OP_ERASE_RETIRED
    )
}

fn status_of(e: SealError) -> u8 {
    match e {
        SealError::Unavailable => 1,
        SealError::AuthorizationDenied => 2,
        SealError::InvalidBinding => 3,
        SealError::CorruptBlob => 4,
        SealError::DuplicateEnrollment => 5,
        // Raised by the client only. The service never answers with it.
        SealError::ServiceNotAuthenticated => 1,
        SealError::RotationIncomplete => 6,
        SealError::RotationState => 7,
    }
}

fn error_of(status: u8) -> SealError {
    match status {
        2 => SealError::AuthorizationDenied,
        3 => SealError::InvalidBinding,
        4 => SealError::CorruptBlob,
        5 => SealError::DuplicateEnrollment,
        6 => SealError::RotationIncomplete,
        7 => SealError::RotationState,
        _ => SealError::Unavailable,
    }
}

/// The digest of the operator seal configuration. A pure function of the epoch.
fn config_digest_of(epoch: u64) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"ccsd-seal-config-v1\0operator-seal-local\0");
    h.update(epoch.to_le_bytes());
    h.finalize().into()
}

fn binding_value(b: &Binding) -> Value {
    codec::array(vec![
        codec::bytes(&b.store_id),
        codec::uint(b.store_incarnation),
        codec::bytes(&b.key_id),
        codec::uint(b.epoch),
        codec::bytes(&b.config_digest),
    ])
}

fn binding_of(f: &mut Fields<'_>) -> Result<Binding, codec::CodecError> {
    let mut b = f.array(5)?;
    let out = Binding {
        store_id: b.fixed()?,
        store_incarnation: b.u64()?,
        key_id: b.fixed()?,
        epoch: b.u64()?,
        config_digest: b.fixed()?,
    };
    b.finish()?;
    Ok(out)
}

// ---- the service ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Registration {
    store_id: [u8; 16],
    incarnation: u64,
    revoked: bool,
    /// The staged KEK epoch this instance's vault was rewrapped to and
    /// committed under, or 0. Only a rotation's promote reads it (ADR 0037).
    marked: u64,
}

/// The KEKs the service opens: the current one and, during a rotation, the
/// staged next one (ADR 0037).
struct Keys {
    current: SoftwareSeal,
    next: Option<SoftwareSeal>,
}

#[path = "operator_seal_rotation.rs"]
mod rotation;
#[cfg(feature = "test-kill-at-step")]
pub use rotation::kill_point;
pub use rotation::{ServiceAdmin, ServiceStatus};

/// The seal service's state: the KEKs and the registry of instance bindings.
pub struct SealService {
    keys: RwLock<Keys>,
    dir: PathBuf,
    registry: Mutex<HashMap<[u8; 16], Registration>>,
    /// The Ed25519 key that proves this service to core (ADR 0038).
    identity: ring::signature::Ed25519KeyPair,
    /// Test-only: promote without waiting for every instance to rewrap.
    #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
    pub defeat_rotation_wait: bool,
    /// Test-only: skip the registry check, to show what it prevents.
    #[cfg(feature = "test-defeat-seal-service-binding")]
    pub defeat_binding_check: bool,
    /// Test-only: the operation whose answers are held back, for how long, and
    /// how many requests were held so far. See [`SealService::stall`].
    #[cfg(test)]
    stalled: Mutex<Option<(u8, Duration, usize)>>,
    /// Test-only: every directory sync of [`SealService::save`] fails.
    #[cfg(test)]
    fail_dir_sync: AtomicBool,
}

impl SealService {
    /// Test-only: holds back every later answer to `op` by `delay`, as a
    /// service whose disk is slow.
    #[cfg(test)]
    pub(crate) fn stall(&self, op: u8, delay: Duration) {
        *self.stalled.lock().unwrap() = Some((op, delay, 0));
    }

    /// Test-only: how many requests [`SealService::stall`] has held back.
    #[cfg(test)]
    pub(crate) fn stalls(&self) -> usize {
        self.stalled.lock().unwrap().map_or(0, |s| s.2)
    }

    #[cfg(test)]
    fn wait_if_stalled(&self, request: &[u8]) {
        let delay = match self.stalled.lock().unwrap().as_mut() {
            Some((op, delay, held)) if op_of(request) == Some(*op) => {
                *held += 1;
                *delay
            }
            _ => return,
        };
        std::thread::sleep(delay);
    }

    /// Opens the KEK and registry in `dir`, creating both on the first start.
    /// `dir` must be mode 0700. A KEK or registry that is unreadable or
    /// malformed is an error, never silently replaced.
    pub fn open_or_create(dir: &Path) -> Result<SealService, SealError> {
        rotation::recover(dir)?;
        let current = if SoftwareSeal::exists(dir) {
            SoftwareSeal::open(dir)?
        } else {
            SoftwareSeal::create(dir)?
        };
        let next = if SoftwareSeal::has_next(dir) {
            let n = SoftwareSeal::open_next(dir)?;
            if Some(n.epoch()) != current.epoch().checked_add(1) {
                return Err(SealError::Unavailable);
            }
            Some(n)
        } else {
            None
        };
        let registry = load_registry(&dir.join(REGISTRY_FILE))?;
        let identity = load_identity(&dir.join(SERVICE_KEY_FILE))?;
        Ok(SealService {
            keys: RwLock::new(Keys { current, next }),
            #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
            defeat_rotation_wait: false,
            dir: dir.to_path_buf(),
            registry: Mutex::new(registry),
            identity,
            #[cfg(feature = "test-defeat-seal-service-binding")]
            defeat_binding_check: false,
            #[cfg(test)]
            stalled: Mutex::new(None),
            #[cfg(test)]
            fail_dir_sync: AtomicBool::new(false),
        })
    }

    /// The public key core pins as `--seal-service-key` (ADR 0038).
    pub fn public_key(&self) -> [u8; 32] {
        use ring::signature::KeyPair;
        let mut k = [0u8; 32];
        k.copy_from_slice(self.identity.public_key().as_ref());
        k
    }

    fn defeat(&self) -> bool {
        #[cfg(feature = "test-defeat-seal-service-binding")]
        {
            self.defeat_binding_check
        }
        #[cfg(not(feature = "test-defeat-seal-service-binding"))]
        {
            false
        }
    }

    fn save(&self, reg: &HashMap<[u8; 16], Registration>) -> Result<(), SealError> {
        let mut rows: Vec<_> = reg.iter().collect();
        rows.sort_by_key(|(id, _)| **id);
        let value = codec::array(
            rows.iter()
                .map(|(id, r)| {
                    codec::array(vec![
                        codec::bytes(*id),
                        codec::bytes(&r.store_id),
                        codec::uint(r.incarnation),
                        codec::uint(u64::from(r.revoked)),
                        codec::uint(r.marked),
                    ])
                })
                .collect(),
        );
        let tmp = self.dir.join("registry.cbor.new");
        let _ = fs::remove_file(&tmp);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| SealError::Unavailable)?;
        f.write_all(&codec::encode(&value))
            .and_then(|_| f.sync_all())
            .map_err(|_| SealError::Unavailable)?;
        // Review finding L6: every caller rolls memory back when this fails,
        // so a rename whose directory sync fails is undone on disk too. The
        // old registry is kept as a hard link until the sync succeeds.
        let path = self.dir.join(REGISTRY_FILE);
        let prev = self.dir.join(REGISTRY_PREV_FILE);
        let _ = fs::remove_file(&prev);
        let had = match fs::hard_link(&path, &prev) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(SealError::Unavailable),
        };
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&prev);
            return Err(SealError::Unavailable);
        }
        if self.sync_dir().is_err() {
            let _ = if had {
                fs::rename(&prev, &path)
            } else {
                fs::remove_file(&path)
            };
            let _ = self.sync_dir();
            return Err(SealError::Unavailable);
        }
        let _ = fs::remove_file(&prev);
        Ok(())
    }

    /// Syncs the service directory, so a rename in it is durable.
    fn sync_dir(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_dir_sync.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected directory sync failure"));
        }
        File::open(&self.dir).and_then(|d| d.sync_all())
    }

    /// Answers one request body with one response body. Never panics on input.
    pub fn handle(&self, request: &[u8]) -> Vec<u8> {
        #[cfg(test)]
        self.wait_if_stalled(request);
        let resp = match self.dispatch(request) {
            Ok(fields) => {
                let mut v = vec![codec::uint(0)];
                v.extend(fields);
                v
            }
            Err(e) => vec![codec::uint(u64::from(status_of(e)))],
        };
        codec::encode(&codec::array(resp))
    }

    fn dispatch(&self, request: &[u8]) -> Result<Vec<Value>, SealError> {
        let bad = |_| SealError::CorruptBlob;
        let value = codec::decode_canonical(request, MAX_FRAME).map_err(bad)?;
        let mut f = Fields::new(&value).map_err(bad)?;
        let op = f.u8().map_err(bad)?;
        let instance: [u8; 16] = f.fixed().map_err(bad)?;
        match op {
            OP_PING => {
                f.finish().map_err(bad)?;
                Ok(vec![])
            }
            OP_HELLO => {
                let nonce: [u8; 32] = f.fixed().map_err(bad)?;
                f.finish().map_err(bad)?;
                let sig = self.identity.sign(&hello_message(&nonce, &instance));
                Ok(vec![codec::bytes(sig.as_ref())])
            }
            OP_INFO => {
                f.finish().map_err(bad)?;
                let keys = self.keys.read().map_err(|_| SealError::Unavailable)?;
                let epoch = keys.current.epoch();
                let next = keys.next.as_ref().map_or(0, |n| n.epoch());
                Ok(vec![
                    codec::uint(epoch),
                    codec::bytes(&config_digest_of(epoch)),
                    codec::uint(next),
                ])
            }
            OP_REGISTER | OP_REBIND => {
                let store: [u8; 16] = f.fixed().map_err(bad)?;
                let inc = f.u64().map_err(bad)?;
                f.finish().map_err(bad)?;
                self.register(op == OP_REBIND, instance, store, inc, None)
            }
            OP_REGISTER_RESTORE => {
                let store: [u8; 16] = f.fixed().map_err(bad)?;
                let inc = f.u64().map_err(bad)?;
                let prior: [u8; 16] = f.fixed().map_err(bad)?;
                f.finish().map_err(bad)?;
                self.register(false, instance, store, inc, Some(prior))
            }
            OP_REVOKE => {
                f.finish().map_err(bad)?;
                let mut reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
                let Some(r) = reg.get_mut(&instance) else {
                    return Err(SealError::AuthorizationDenied);
                };
                let before = *r;
                r.revoked = true;
                if let Err(e) = self.save(&reg) {
                    reg.insert(instance, before);
                    return Err(e);
                }
                Ok(vec![])
            }
            OP_SEAL | OP_UNSEAL => {
                let binding = binding_of(&mut f).map_err(bad)?;
                let data = f.blob(MAX_FRAME).map_err(bad)?.to_vec();
                f.finish().map_err(bad)?;
                self.authorize(&instance, &binding)?;
                self.wrap(op == OP_SEAL, &data, &binding)
            }
            OP_STAGE => {
                f.finish().map_err(bad)?;
                self.stage()
            }
            OP_MARK => {
                let epoch = f.u64().map_err(bad)?;
                f.finish().map_err(bad)?;
                self.mark(&instance, epoch)
            }
            OP_PROMOTE => {
                let epoch = f.u64().map_err(bad)?;
                f.finish().map_err(bad)?;
                self.promote(epoch)
            }
            OP_ERASE_RETIRED => {
                f.finish().map_err(bad)?;
                self.erase_retired()
            }
            OP_STATUS => {
                f.finish().map_err(bad)?;
                self.status()
            }
            _ => Err(SealError::CorruptBlob),
        }
    }

    /// One unrevoked instance holds a store at an incarnation (ADR 0022 item 4).
    /// A register or rebind is refused with `DuplicateEnrollment` while another
    /// unrevoked instance holds the same store at an equal or later incarnation.
    /// A restore (`prior` set) names the old store's instance, which must be
    /// registered, unrevoked and bound to the same store at an earlier
    /// incarnation. It revokes the abandoned instances of an earlier attempt at
    /// the same incarnation, then registers, in one save (ADR 0029 item 5).
    fn register(
        &self,
        rebind: bool,
        instance: [u8; 16],
        store_id: [u8; 16],
        incarnation: u64,
        prior: Option<[u8; 16]>,
    ) -> Result<Vec<Value>, SealError> {
        let mut reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let before = reg.get(&instance).copied();
        match (before, rebind) {
            (Some(r), _) if r.revoked => return Err(SealError::AuthorizationDenied),
            (None, true) => return Err(SealError::AuthorizationDenied),
            (Some(r), false) => {
                // Registering again is idempotent for the same binding only.
                return if r.store_id == store_id && r.incarnation == incarnation {
                    Ok(vec![])
                } else {
                    Err(SealError::InvalidBinding)
                };
            }
            (Some(r), true) if r.store_id != store_id || incarnation <= r.incarnation => {
                return Err(SealError::InvalidBinding);
            }
            _ => {}
        }
        let holders: Vec<([u8; 16], Registration)> = reg
            .iter()
            .filter(|(id, r)| {
                **id != instance
                    && !r.revoked
                    && r.store_id == store_id
                    && r.incarnation >= incarnation
            })
            .map(|(id, r)| (*id, *r))
            .collect();
        let mut abandoned = Vec::new();
        if !self.defeat() && !holders.is_empty() {
            let Some(prior) = prior else {
                return Err(SealError::DuplicateEnrollment);
            };
            let opens = reg.get(&prior).is_some_and(|p| {
                !p.revoked && p.store_id == store_id && p.incarnation < incarnation
            });
            if !opens {
                return Err(SealError::DuplicateEnrollment);
            }
            // Only an earlier attempt at this very incarnation is replaced.
            if holders.iter().any(|(_, r)| r.incarnation != incarnation) {
                return Err(SealError::DuplicateEnrollment);
            }
            abandoned = holders;
        }
        let snapshot = reg.clone();
        for (id, r) in &abandoned {
            reg.insert(
                *id,
                Registration {
                    revoked: true,
                    ..*r
                },
            );
        }
        reg.insert(
            instance,
            Registration {
                store_id,
                incarnation,
                revoked: false,
                marked: 0,
            },
        );
        if let Err(e) = self.save(&reg) {
            *reg = snapshot;
            return Err(e);
        }
        Ok(vec![])
    }

    /// The instance must be registered, not revoked, and bound to exactly the
    /// store and incarnation the request presents.
    fn authorize(&self, instance: &[u8; 16], binding: &Binding) -> Result<(), SealError> {
        if self.defeat() {
            return Ok(());
        }
        let reg = self.registry.lock().map_err(|_| SealError::Unavailable)?;
        let Some(r) = reg.get(instance) else {
            return Err(SealError::AuthorizationDenied);
        };
        if r.revoked {
            return Err(SealError::AuthorizationDenied);
        }
        if r.store_id != binding.store_id || r.incarnation != binding.store_incarnation {
            return Err(SealError::InvalidBinding);
        }
        Ok(())
    }

    /// Wraps or unwraps with the KEK the binding's epoch names: the current
    /// one, or the staged one during a rotation (ADR 0037). The operator
    /// configuration digest is a function of the epoch, so it is swapped for
    /// the inner backend's own.
    fn wrap(&self, seal: bool, data: &[u8], binding: &Binding) -> Result<Vec<Value>, SealError> {
        let keys = self.keys.read().map_err(|_| SealError::Unavailable)?;
        let inner_seal = match &keys.next {
            Some(n) if n.epoch() == binding.epoch => n,
            _ => &keys.current,
        };
        if binding.config_digest != config_digest_of(inner_seal.epoch()) {
            return Err(SealError::InvalidBinding);
        }
        let mut inner = *binding;
        inner.config_digest = inner_seal.config_digest();
        if seal {
            let blob = inner_seal.seal(data, &inner)?;
            Ok(vec![codec::bytes(&blob)])
        } else {
            let key = inner_seal.unseal(data, &inner, &UnsealAuth::core())?;
            Ok(vec![codec::bytes(&key)])
        }
    }
}

fn hello_message(nonce: &[u8; 32], instance: &[u8; 16]) -> Vec<u8> {
    let mut m = HELLO_CONTEXT.to_vec();
    m.extend_from_slice(nonce);
    m.extend_from_slice(instance);
    m
}

/// Reads the service's signing key, creating it (PKCS#8, mode 0600) on the
/// first start. A key file others can read is refused.
fn load_identity(path: &Path) -> Result<ring::signature::Ed25519KeyPair, SealError> {
    use ring::signature::Ed25519KeyPair;
    match fs::read(path) {
        Ok(b) => {
            let mode = fs::metadata(path)
                .map_err(|_| SealError::Unavailable)?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(SealError::Unavailable);
            }
            Ed25519KeyPair::from_pkcs8(&b).map_err(|_| SealError::Unavailable)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| SealError::Unavailable)?;
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|_| SealError::Unavailable)?;
            f.write_all(doc.as_ref())
                .and_then(|_| f.sync_all())
                .map_err(|_| SealError::Unavailable)?;
            Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| SealError::Unavailable)
        }
        Err(_) => Err(SealError::Unavailable),
    }
}

fn load_registry(path: &Path) -> Result<HashMap<[u8; 16], Registration>, SealError> {
    let mut out = HashMap::new();
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(_) => return Err(SealError::Unavailable),
    };
    if f.metadata()
        .map_err(|_| SealError::Unavailable)?
        .permissions()
        .mode()
        & 0o077
        != 0
    {
        return Err(SealError::Unavailable);
    }
    let mut raw = Vec::new();
    (&mut f)
        .take(MAX_FRAME as u64)
        .read_to_end(&mut raw)
        .map_err(|_| SealError::Unavailable)?;
    let bad = |_| SealError::Unavailable;
    let value = codec::decode_canonical(&raw, MAX_FRAME).map_err(bad)?;
    let mut rows = Fields::new(&value).map_err(bad)?;
    while rows.remaining() > 0 {
        let mut r = rows.array(5).map_err(bad)?;
        let id: [u8; 16] = r.fixed().map_err(bad)?;
        let reg = Registration {
            store_id: r.fixed().map_err(bad)?,
            incarnation: r.u64().map_err(bad)?,
            revoked: r.u8().map_err(bad)? != 0,
            // A registry written before ADR 0037 has no mark.
            marked: if r.remaining() > 0 {
                r.u64().map_err(bad)?
            } else {
                0
            },
        };
        r.finish().map_err(bad)?;
        out.insert(id, reg);
    }
    Ok(out)
}

fn read_frame(s: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0u8; n];
    s.read_exact(&mut body)?;
    Ok(body)
}

fn write_frame(s: &mut UnixStream, body: &[u8]) -> std::io::Result<()> {
    s.write_all(&(body.len() as u32).to_be_bytes())?;
    s.write_all(body)?;
    s.flush()
}

/// A running service loop. Dropping it stops the loop and removes the socket.
pub struct ServiceHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    socket: PathBuf,
}

impl ServiceHandle {
    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        self.halt();
    }
}

fn instance_of(request: &[u8]) -> Result<[u8; 16], SealError> {
    let bad = |_| SealError::CorruptBlob;
    let v = codec::decode_canonical(request, MAX_FRAME).map_err(bad)?;
    let mut f = Fields::new(&v).map_err(bad)?;
    f.u8().map_err(bad)?;
    f.fixed().map_err(bad)
}

fn is_hello(request: &[u8]) -> bool {
    op_of(request) == Some(OP_HELLO)
}

fn op_of(request: &[u8]) -> Option<u8> {
    codec::decode_canonical(request, MAX_FRAME)
        .ok()
        .and_then(|v| Fields::new(&v).ok().and_then(|mut f| f.u8().ok()))
}

/// Opens the socket to a group (ADR 0038): owner and group may connect, the
/// peer UID check still decides who is answered. `None` keeps it 0600.
///
/// The service binary sets the group inside the private bind directory with
/// `ccsd_peercred::bind_private_group`. This acts on a path that already
/// exists, so it refuses anything but a socket and never follows a symlink
/// (review of 11 December 2026, finding I6).
pub fn set_socket_access(socket: &Path, gid: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;
    if !fs::symlink_metadata(socket)?.file_type().is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a socket", socket.display()),
        ));
    }
    let mode = match gid {
        Some(g) => {
            let c = std::ffi::CString::new(socket.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: `c` is a valid NUL-terminated path. uid -1 leaves the
            // owner. lchown never follows a symlink.
            if unsafe { libc::lchown(c.as_ptr(), u32::MAX, g) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            0o660
        }
        None => 0o600,
    };
    fs::set_permissions(socket, fs::Permissions::from_mode(mode))
}

/// Binds `socket` (mode 0600) and serves `service` on a thread. Only a peer
/// whose kernel UID is `allowed_uid` is answered.
pub fn spawn(
    service: Arc<SealService>,
    socket: &Path,
    allowed_uid: u32,
) -> std::io::Result<ServiceHandle> {
    let listener = ccsd_peercred::bind_private(socket)?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let thread = std::thread::spawn(move || serve(listener, service, allowed_uid, flag));
    Ok(ServiceHandle {
        stop,
        thread: Some(thread),
        socket: socket.to_path_buf(),
    })
}

/// The accept loop. Returns when `stop` is set.
pub fn serve(
    listener: UnixListener,
    service: Arc<SealService>,
    allowed_uid: u32,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut s, _)) => {
                let svc = Arc::clone(&service);
                std::thread::spawn(move || {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
                    match ccsd_peercred::peer_credentials(&s) {
                        Ok(p) if p.uid == allowed_uid => {}
                        _ => return,
                    }
                    // At most a hello, then the request.
                    for _ in 0..2 {
                        let Ok(req) = read_frame(&mut s) else { return };
                        if write_frame(&mut s, &svc.handle(&req)).is_err() || !is_hello(&req) {
                            return;
                        }
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

// ---- the client -------------------------------------------------------------

/// One request and one response. A failure to reach the peer is `Unavailable`.
pub trait Transport: Send + Sync {
    fn call(&self, request: &[u8]) -> Result<Vec<u8>, SealError>;
}

/// The Unix socket transport: one connection per request, so a service that
/// restarts is reached again with no stale connection to repair.
pub struct UnixTransport {
    socket: PathBuf,
    peer: SealPeer,
    /// How long a reply that waits for the service's disk is waited for.
    durable_timeout: Duration,
    /// Test-only: skip the peer UID and key checks, to show what they prevent.
    #[cfg(feature = "test-defeat-seal-peer-check")]
    pub defeat_peer_check: bool,
}

/// Who core accepts behind the seal socket (ADR 0038): the kernel UID of the
/// process that bound it, and, when pinned, the service's Ed25519 public key.
/// The hardened profile requires both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealPeer {
    pub uid: u32,
    pub key: Option<[u8; 32]>,
}

impl SealPeer {
    /// This process's own UID and no pinned key: the one-UID development case.
    pub fn own() -> SealPeer {
        // SAFETY: getuid cannot fail.
        SealPeer {
            uid: unsafe { libc::getuid() },
            key: None,
        }
    }
}

impl UnixTransport {
    pub fn new(socket: &Path, peer: SealPeer) -> UnixTransport {
        UnixTransport {
            socket: socket.to_path_buf(),
            peer,
            durable_timeout: DURABLE_TIMEOUT,
            #[cfg(feature = "test-defeat-seal-peer-check")]
            defeat_peer_check: false,
        }
    }

    /// The service proves its key over a fresh nonce, or this refuses.
    fn authenticate(&self, s: &mut UnixStream, request: &[u8]) -> Result<(), SealError> {
        let Some(key) = self.peer.key else {
            return Ok(());
        };
        let instance = &instance_of(request)?;
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| SealError::Unavailable)?;
        let hello = codec::encode(&codec::array(vec![
            codec::uint(u64::from(OP_HELLO)),
            codec::bytes(instance),
            codec::bytes(&nonce),
        ]));
        let no = SealError::ServiceNotAuthenticated;
        // No answer at all is a peer that cannot be reached, not one that
        // failed the proof: a stalled or cut forward (an ssh `-R` socket whose
        // far side is gone) times out here after IO_TIMEOUT. Only the nonce
        // was sent. An answer that does not prove the key is refused by name
        // below (feature `ccsd-operator-seal-remote-over-ssh`).
        write_frame(s, &hello).map_err(|_| SealError::Unavailable)?;
        let resp = read_frame(s).map_err(|_| SealError::Unavailable)?;
        let v = codec::decode_canonical(&resp, MAX_FRAME).map_err(|_| no)?;
        let mut f = Fields::new(&v).map_err(|_| no)?;
        if f.u8().map_err(|_| no)? != 0 {
            return Err(no);
        }
        let sig = f.blob(64).map_err(|_| no)?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(&hello_message(&nonce, instance), sig)
            .map_err(|_| SealError::ServiceNotAuthenticated)
    }
}

impl Transport for UnixTransport {
    fn call(&self, request: &[u8]) -> Result<Vec<u8>, SealError> {
        let started = Instant::now();
        let out = self.exchange(request);
        let op = op_of(request).unwrap_or(0);
        crate::bound_timing::record("seal-client", op, started, out.is_ok());
        out
    }
}

impl UnixTransport {
    fn exchange(&self, request: &[u8]) -> Result<Vec<u8>, SealError> {
        let mut s = UnixStream::connect(&self.socket).map_err(|_| SealError::Unavailable)?;
        s.set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|_| s.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(|_| SealError::Unavailable)?;
        // The kernel recorded the peer's UID when it called listen(). Nothing
        // is sent to a socket held by another UID (ADR 0038).
        #[cfg(feature = "test-defeat-seal-peer-check")]
        if self.defeat_peer_check {
            write_frame(&mut s, request).map_err(|_| SealError::Unavailable)?;
            return read_frame(&mut s).map_err(|_| SealError::Unavailable);
        }
        match ccsd_peercred::peer_credentials(&s) {
            Ok(p) if p.uid == self.peer.uid => {}
            _ => return Err(SealError::ServiceNotAuthenticated),
        }
        self.authenticate(&mut s, request)?;
        if op_of(request).is_some_and(writes_first) {
            s.set_read_timeout(Some(self.durable_timeout))
                .map_err(|_| SealError::Unavailable)?;
        }
        write_frame(&mut s, request).map_err(|_| SealError::Unavailable)?;
        read_frame(&mut s).map_err(|_| SealError::Unavailable)
    }
}

/// Core's side: a [`SealBackend`] that asks the seal service.
pub struct OperatorSeal {
    transport: Box<dyn Transport>,
    instance: [u8; 16],
    epoch: u64,
    digest: [u8; 32],
    /// The staged KEK epoch the service offered at connect, or 0.
    staged: u64,
}

impl std::fmt::Debug for OperatorSeal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperatorSeal")
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

impl OperatorSeal {
    /// Connects and reads the service's epoch. Fails with `Unavailable` when
    /// the service cannot be reached: nothing falls back to a local key.
    pub fn connect(
        transport: Box<dyn Transport>,
        instance: [u8; 16],
    ) -> Result<OperatorSeal, SealError> {
        let mut s = OperatorSeal {
            transport,
            instance,
            epoch: 0,
            digest: [0; 32],
            staged: 0,
        };
        let r = s.rpc(OP_INFO, vec![])?;
        let mut f = Fields::new(&r).map_err(|_| SealError::CorruptBlob)?;
        let bad = |_| SealError::CorruptBlob;
        f.u8().map_err(bad)?;
        s.epoch = f.u64().map_err(bad)?;
        s.digest = f.fixed().map_err(bad)?;
        // A service from before ADR 0037 sends no staged epoch.
        s.staged = if f.remaining() > 0 {
            f.u64().map_err(bad)?
        } else {
            0
        };
        if s.epoch == 0 || s.digest != config_digest_of(s.epoch) {
            return Err(SealError::Unavailable);
        }
        Ok(s)
    }

    /// As [`Self::connect_peer`], for a call core makes while it holds the
    /// state lock of a store whose vault is live: even a reply that waits for
    /// the service's disk is given up after [`IO_TIMEOUT`], so a stalled
    /// service holds back a waiting denial no longer than that.
    pub(crate) fn connect_under_live_vault(
        socket: &Path,
        instance: [u8; 16],
        peer: &SealPeer,
    ) -> Result<OperatorSeal, SealError> {
        let mut transport = UnixTransport::new(socket, peer.clone());
        transport.durable_timeout = IO_TIMEOUT;
        OperatorSeal::connect(Box::new(transport), instance)
    }

    /// Connects over a Unix socket held by `service_uid`. A socket whose kernel
    /// peer UID differs is refused before any request is sent (ADR 0038).
    pub fn connect_unix(
        socket: &Path,
        instance: [u8; 16],
        service_uid: u32,
    ) -> Result<OperatorSeal, SealError> {
        OperatorSeal::connect_peer(
            socket,
            instance,
            &SealPeer {
                uid: service_uid,
                key: None,
            },
        )
    }

    /// As [`Self::connect_unix`], with the full peer: the UID and, when
    /// pinned, the service key the service must prove on every connection.
    pub fn connect_peer(
        socket: &Path,
        instance: [u8; 16],
        peer: &SealPeer,
    ) -> Result<OperatorSeal, SealError> {
        OperatorSeal::connect(Box::new(UnixTransport::new(socket, peer.clone())), instance)
    }

    /// As [`OperatorSeal::connect_unix`], and the seal is pinned to the staged
    /// KEK epoch when `epoch` names it, which is how a vault rewrapped to the
    /// staged KEK opens before the service promotes it (ADR 0037). Any other
    /// epoch leaves the current KEK, and a vault that names another epoch
    /// then refuses to open.
    pub fn connect_unix_at(
        socket: &Path,
        instance: [u8; 16],
        epoch: Option<u64>,
        peer: &SealPeer,
    ) -> Result<OperatorSeal, SealError> {
        let mut s = OperatorSeal::connect_peer(socket, instance, peer)?;
        if let Some(e) = epoch.filter(|e| *e != 0 && *e == s.staged) {
            s.pin_staged(e);
        }
        Ok(s)
    }

    /// Connects pinned to the staged KEK. `RotationState` when none is staged.
    pub fn connect_staged(
        socket: &Path,
        instance: [u8; 16],
        peer: &SealPeer,
    ) -> Result<OperatorSeal, SealError> {
        let mut s = OperatorSeal::connect_peer(socket, instance, peer)?;
        if s.staged == 0 {
            return Err(SealError::RotationState);
        }
        s.pin_staged(s.staged);
        Ok(s)
    }

    fn pin_staged(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.digest = config_digest_of(epoch);
    }

    /// Whether this seal is pinned to the staged KEK, so the service still has
    /// to be told this instance's vault committed under it.
    pub fn on_staged(&self) -> bool {
        self.staged != 0 && self.staged == self.epoch
    }

    /// Tells the service this instance's vault is committed under the staged
    /// KEK. Idempotent. The service's promote waits for every unrevoked one.
    pub fn mark_rewrapped(&self) -> Result<(), SealError> {
        self.rpc(OP_MARK, vec![codec::uint(self.epoch)]).map(|_| ())
    }

    pub fn instance(&self) -> [u8; 16] {
        self.instance
    }

    /// Registers this instance for `store_id` at `incarnation`.
    pub fn register(&self, store_id: [u8; 16], incarnation: u64) -> Result<(), SealError> {
        self.rpc(
            OP_REGISTER,
            vec![codec::bytes(&store_id), codec::uint(incarnation)],
        )
        .map(|_| ())
    }

    /// Registers this instance for `store_id` at `incarnation` as a restore
    /// from `prior`, the old store's instance. It replaces an earlier attempt's
    /// instance at the same incarnation (ADR 0029).
    pub fn register_restore(
        &self,
        store_id: [u8; 16],
        incarnation: u64,
        prior: [u8; 16],
    ) -> Result<(), SealError> {
        self.rpc(
            OP_REGISTER_RESTORE,
            vec![
                codec::bytes(&store_id),
                codec::uint(incarnation),
                codec::bytes(&prior),
            ],
        )
        .map(|_| ())
    }

    /// Moves this instance's binding to a later incarnation of the same store.
    /// Blobs of the earlier incarnation are refused afterward.
    pub fn rebind(&self, store_id: [u8; 16], incarnation: u64) -> Result<(), SealError> {
        self.rpc(
            OP_REBIND,
            vec![codec::bytes(&store_id), codec::uint(incarnation)],
        )
        .map(|_| ())
    }

    /// Revokes this instance for good. The service keeps it revoked.
    pub fn revoke(&self) -> Result<(), SealError> {
        self.rpc(OP_REVOKE, vec![]).map(|_| ())
    }

    /// Reads the registry state back through a probe seal. `true` only when
    /// the service refuses this instance as revoked or unknown
    /// (`AuthorizationDenied`). A live instance answers a probe bound to a
    /// store it does not hold with `InvalidBinding`, and a service that does
    /// not check answers `Ok`: both are `false`. A service that cannot be
    /// reached is an error, never `true` (ADR 0019).
    pub fn confirm_revoked(&self) -> Result<bool, SealError> {
        let probe = Binding {
            store_id: [0xEE; 16],
            store_incarnation: u64::MAX,
            key_id: [0xEE; 16],
            epoch: self.epoch,
            config_digest: self.digest,
        };
        match self.seal(b"revoke-probe", &probe) {
            Err(SealError::AuthorizationDenied) => Ok(true),
            Ok(_) | Err(SealError::InvalidBinding) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Sends one request. Returns the decoded response when its status is 0.
    fn rpc(&self, op: u8, args: Vec<Value>) -> Result<Value, SealError> {
        let mut req = vec![codec::uint(u64::from(op)), codec::bytes(&self.instance)];
        req.extend(args);
        let body = self.transport.call(&codec::encode(&codec::array(req)))?;
        let value =
            codec::decode_canonical(&body, MAX_FRAME).map_err(|_| SealError::Unavailable)?;
        let status = Fields::new(&value)
            .and_then(|mut f| f.u8())
            .map_err(|_| SealError::Unavailable)?;
        if status == 0 {
            Ok(value)
        } else {
            Err(error_of(status))
        }
    }

    fn payload(value: &Value) -> Result<Zeroizing<Vec<u8>>, SealError> {
        let mut f = Fields::new(value).map_err(|_| SealError::CorruptBlob)?;
        f.u8().map_err(|_| SealError::CorruptBlob)?;
        f.blob(MAX_FRAME)
            .map(|b| Zeroizing::new(b.to_vec()))
            .map_err(|_| SealError::CorruptBlob)
    }
}

impl SealBackend for OperatorSeal {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            name: "operator-seal-service",
            profile: PROFILE,
            // The unwrapped data key travels back to core and sits in core's memory.
            key_bytes_return_to_process: true,
            resists_host_root: false,
            hardened: false,
        }
    }

    fn config_digest(&self) -> [u8; 32] {
        self.digest
    }

    fn epoch(&self) -> u64 {
        self.epoch
    }

    fn seal(&self, key: &[u8], binding: &Binding) -> Result<Vec<u8>, SealError> {
        if key.len() > MAX_PLAINTEXT {
            return Err(SealError::InvalidBinding);
        }
        let r = self.rpc(OP_SEAL, vec![binding_value(binding), codec::bytes(key)])?;
        OperatorSeal::payload(&r).map(|b| b.to_vec())
    }

    fn unseal(
        &self,
        blob: &[u8],
        binding: &Binding,
        _auth: &UnsealAuth,
    ) -> Result<Zeroizing<Vec<u8>>, SealError> {
        let r = self.rpc(OP_UNSEAL, vec![binding_value(binding), codec::bytes(blob)])?;
        OperatorSeal::payload(&r)
    }

    fn health(&self) -> Health {
        match self.rpc(OP_PING, vec![]) {
            Ok(_) => Health::Ready,
            Err(_) => Health::Unavailable,
        }
    }
}

// ---- core's instance identity -------------------------------------------------

/// Reads core's instance identity from `dir`, or creates it when `create`.
pub fn load_instance(dir: &Path, create: bool) -> Result<[u8; 16], SealError> {
    let path = dir.join(INSTANCE_FILE);
    match fs::read(&path) {
        Ok(b) if b.len() == 16 => {
            let mut id = [0u8; 16];
            id.copy_from_slice(&b);
            Ok(id)
        }
        Ok(_) => Err(SealError::Unavailable),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let mut id = [0u8; 16];
            getrandom::fill(&mut id).map_err(|_| SealError::Unavailable)?;
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|_| SealError::Unavailable)?;
            f.write_all(&id)
                .and_then(|_| f.sync_all())
                .map_err(|_| SealError::Unavailable)?;
            Ok(id)
        }
        Err(_) => Err(SealError::Unavailable),
    }
}

/// Writes core's instance identity `id` into `dir`. Refuses a file that is
/// already there. A restore under the operator seal uses it so the new store
/// holds the instance the fencing setup names (ADR 0029).
pub fn store_instance(dir: &Path, id: [u8; 16]) -> Result<(), SealError> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(INSTANCE_FILE))
        .map_err(|_| SealError::Unavailable)?;
    f.write_all(&id)
        .and_then(|_| f.sync_all())
        .map_err(|_| SealError::Unavailable)
}

#[cfg(test)]
#[path = "operator_seal_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "operator_seal_peer_tests.rs"]
mod peer_tests;
