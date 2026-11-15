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
use std::time::Duration;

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
const MAX_FRAME: usize = MAX_PLAINTEXT + 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

const OP_INFO: u8 = 1;
const OP_REGISTER: u8 = 2;
const OP_REBIND: u8 = 3;
const OP_REVOKE: u8 = 4;
const OP_SEAL: u8 = 5;
const OP_UNSEAL: u8 = 6;
const OP_PING: u8 = 7;
const OP_REGISTER_RESTORE: u8 = 8;
// The service's own KEK rotation (ADR 0037). Operator steps: stage, promote,
// erase the retired KEK, read the status. Core's step: mark one instance.
const OP_STAGE: u8 = 9;
const OP_MARK: u8 = 10;
const OP_PROMOTE: u8 = 11;
const OP_ERASE_RETIRED: u8 = 12;
const OP_STATUS: u8 = 13;

fn status_of(e: SealError) -> u8 {
    match e {
        SealError::Unavailable => 1,
        SealError::AuthorizationDenied => 2,
        SealError::InvalidBinding => 3,
        SealError::CorruptBlob => 4,
        SealError::DuplicateEnrollment => 5,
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
    /// Test-only: promote without waiting for every instance to rewrap.
    #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
    pub defeat_rotation_wait: bool,
    /// Test-only: skip the registry check, to show what it prevents.
    #[cfg(feature = "test-defeat-seal-service-binding")]
    pub defeat_binding_check: bool,
}

impl SealService {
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
        Ok(SealService {
            keys: RwLock::new(Keys { current, next }),
            #[cfg(feature = "test-defeat-seal-service-rotation-wait")]
            defeat_rotation_wait: false,
            dir: dir.to_path_buf(),
            registry: Mutex::new(registry),
            #[cfg(feature = "test-defeat-seal-service-binding")]
            defeat_binding_check: false,
        })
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
        fs::rename(&tmp, self.dir.join(REGISTRY_FILE)).map_err(|_| SealError::Unavailable)?;
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| SealError::Unavailable)
    }

    /// Answers one request body with one response body. Never panics on input.
    pub fn handle(&self, request: &[u8]) -> Vec<u8> {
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
                    if let Ok(req) = read_frame(&mut s) {
                        let _ = write_frame(&mut s, &svc.handle(&req));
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
}

impl UnixTransport {
    pub fn new(socket: &Path) -> UnixTransport {
        UnixTransport {
            socket: socket.to_path_buf(),
        }
    }
}

impl Transport for UnixTransport {
    fn call(&self, request: &[u8]) -> Result<Vec<u8>, SealError> {
        let mut s = UnixStream::connect(&self.socket).map_err(|_| SealError::Unavailable)?;
        s.set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|_| s.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(|_| SealError::Unavailable)?;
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

    /// As [`OperatorSeal::connect_unix`], and the seal is pinned to the staged
    /// KEK epoch when `epoch` names it, which is how a vault rewrapped to the
    /// staged KEK opens before the service promotes it (ADR 0037). Any other
    /// epoch leaves the current KEK, and a vault that names another epoch
    /// then refuses to open.
    pub fn connect_unix_at(
        socket: &Path,
        instance: [u8; 16],
        epoch: Option<u64>,
    ) -> Result<OperatorSeal, SealError> {
        let mut s = OperatorSeal::connect_unix(socket, instance)?;
        if let Some(e) = epoch.filter(|e| *e != 0 && *e == s.staged) {
            s.pin_staged(e);
        }
        Ok(s)
    }

    /// Connects pinned to the staged KEK. `RotationState` when none is staged.
    pub fn connect_staged(socket: &Path, instance: [u8; 16]) -> Result<OperatorSeal, SealError> {
        let mut s = OperatorSeal::connect_unix(socket, instance)?;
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

    /// Connects over a Unix socket.
    pub fn connect_unix(socket: &Path, instance: [u8; 16]) -> Result<OperatorSeal, SealError> {
        OperatorSeal::connect(Box::new(UnixTransport::new(socket)), instance)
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
