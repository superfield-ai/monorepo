//! Library tests of the operator seal service and its client (ADR 0022): seal,
//! unseal, a binding of another store, another incarnation and a revoked
//! instance, a service restart, and a service that is down. The process test
//! with the real binaries is `tests/operator_seal_process.rs`.

use super::*;
use std::sync::Arc;

const STORE: [u8; 16] = [1; 16];
const OTHER_STORE: [u8; 16] = [2; 16];
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

struct Rig {
    _root: tempfile::TempDir,
    dir: PathBuf,
    socket: PathBuf,
    handle: Option<ServiceHandle>,
}

impl Rig {
    fn new() -> Rig {
        // Short, private, outside /tmp: the socket path must fit in 107 bytes.
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        fs::create_dir_all(&base).unwrap();
        let root = tempfile::Builder::new()
            .prefix("oss-")
            .tempdir_in(&base)
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut r = Rig {
            dir: root.path().join("svc"),
            socket: root.path().join("s.sock"),
            _root: root,
            handle: None,
        };
        r.start(false);
        r
    }

    fn start(&mut self, defeat: bool) {
        #[allow(unused_mut)]
        let mut svc = SealService::open_or_create(&self.dir).unwrap();
        #[cfg(feature = "test-defeat-seal-service-binding")]
        {
            svc.defeat_binding_check = defeat;
        }
        #[cfg(not(feature = "test-defeat-seal-service-binding"))]
        let _ = defeat;
        let uid = unsafe { libc::getuid() };
        self.handle = Some(spawn(Arc::new(svc), &self.socket, uid).unwrap());
    }

    fn stop(&mut self) {
        self.handle.take().unwrap().stop();
    }

    fn client(&self, instance: u8) -> OperatorSeal {
        OperatorSeal::connect_unix(&self.socket, [instance; 16]).unwrap()
    }
}

fn binding(s: &OperatorSeal, store: [u8; 16], inc: u64) -> Binding {
    Binding {
        store_id: store,
        store_incarnation: inc,
        key_id: [9; 16],
        epoch: s.epoch(),
        config_digest: s.config_digest(),
    }
}

fn unseal(s: &OperatorSeal, blob: &[u8], b: &Binding) -> Result<Zeroizing<Vec<u8>>, SealError> {
    s.unseal(blob, b, &UnsealAuth::core())
}

#[test]
fn seal_and_unseal_through_the_service_with_honest_capabilities() {
    let rig = Rig::new();
    let s = rig.client(1);
    s.register(STORE, 1).unwrap();
    let b = binding(&s, STORE, 1);
    let blob = s.seal(KEY, &b).unwrap();
    assert!(!blob.windows(KEY.len()).any(|w| w == KEY));
    assert_eq!(&unseal(&s, &blob, &b).unwrap()[..], KEY);
    let c = s.capabilities();
    assert_eq!(c.profile, "operator-seal-local");
    assert!(c.key_bytes_return_to_process);
    assert!(!c.hardened);
    assert_eq!(s.health(), Health::Ready);
    // The KEK is in the service's directory, mode 0700, and nowhere else.
    assert!(SoftwareSeal::exists(&rig.dir));
    let mode = fs::metadata(&rig.dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0);
    assert!(!format!("{s:?}").contains("kek"));
}

#[test]
fn an_unregistered_instance_cannot_seal_or_unseal() {
    let rig = Rig::new();
    let s = rig.client(1);
    let b = binding(&s, STORE, 1);
    assert_eq!(s.seal(KEY, &b), Err(SealError::AuthorizationDenied));
    assert_eq!(
        unseal(&s, &[0u8; 100], &b),
        Err(SealError::AuthorizationDenied)
    );
}

#[test]
fn a_binding_of_another_store_is_refused() {
    let rig = Rig::new();
    let (a, b) = (rig.client(1), rig.client(2));
    a.register(STORE, 1).unwrap();
    b.register(OTHER_STORE, 1).unwrap();
    // B's own blob, under B's own binding.
    let blob = b.seal(KEY, &binding(&b, OTHER_STORE, 1)).unwrap();
    // A presents B's store in the binding: the blob would open, the registry refuses.
    assert_eq!(
        unseal(&a, &blob, &binding(&a, OTHER_STORE, 1)),
        Err(SealError::InvalidBinding)
    );
    assert_eq!(
        a.seal(KEY, &binding(&a, OTHER_STORE, 1)),
        Err(SealError::InvalidBinding)
    );
    // The same instance cannot move to another store either.
    assert_eq!(a.register(OTHER_STORE, 1), Err(SealError::InvalidBinding));
    assert_eq!(a.rebind(OTHER_STORE, 2), Err(SealError::InvalidBinding));
}

#[test]
fn a_binding_of_another_incarnation_is_refused_after_a_rebind() {
    let rig = Rig::new();
    let s = rig.client(1);
    s.register(STORE, 1).unwrap();
    let old = binding(&s, STORE, 1);
    let blob = s.seal(KEY, &old).unwrap();
    // A different incarnation is refused before any rebind.
    assert_eq!(
        unseal(&s, &blob, &binding(&s, STORE, 2)),
        Err(SealError::InvalidBinding)
    );
    // The restore fenced the old life: the instance now holds incarnation 2.
    s.rebind(STORE, 2).unwrap();
    assert_eq!(unseal(&s, &blob, &old), Err(SealError::InvalidBinding));
    let new = binding(&s, STORE, 2);
    let blob2 = s.seal(KEY, &new).unwrap();
    assert_eq!(&unseal(&s, &blob2, &new).unwrap()[..], KEY);
    // The incarnation never goes back.
    assert_eq!(s.rebind(STORE, 1), Err(SealError::InvalidBinding));
    assert_eq!(s.rebind(STORE, 2), Err(SealError::InvalidBinding));
}

#[test]
fn a_revoked_binding_is_refused_and_stays_revoked_across_a_restart() {
    let mut rig = Rig::new();
    let s = rig.client(1);
    s.register(STORE, 1).unwrap();
    let b = binding(&s, STORE, 1);
    let blob = s.seal(KEY, &b).unwrap();
    s.revoke().unwrap();
    assert_eq!(unseal(&s, &blob, &b), Err(SealError::AuthorizationDenied));
    assert_eq!(s.seal(KEY, &b), Err(SealError::AuthorizationDenied));
    // A revoked instance cannot register again or rebind.
    assert_eq!(s.register(STORE, 1), Err(SealError::AuthorizationDenied));
    assert_eq!(s.rebind(STORE, 2), Err(SealError::AuthorizationDenied));
    rig.stop();
    rig.start(false);
    let s = rig.client(1);
    assert_eq!(unseal(&s, &blob, &b), Err(SealError::AuthorizationDenied));
    assert_eq!(s.register(STORE, 1), Err(SealError::AuthorizationDenied));
    // Another instance is unaffected.
    let t = rig.client(2);
    t.register(STORE, 1).unwrap();
    assert!(t.seal(KEY, &binding(&t, STORE, 1)).is_ok());
}

#[test]
fn a_restart_keeps_the_kek_and_the_registered_bindings() {
    let mut rig = Rig::new();
    let s = rig.client(1);
    s.register(STORE, 1).unwrap();
    s.rebind(STORE, 2).unwrap();
    let b = binding(&s, STORE, 2);
    let blob = s.seal(KEY, &b).unwrap();
    rig.stop();
    // While the service is down the client sees it, and recovers after.
    assert_eq!(s.health(), Health::Unavailable);
    rig.start(false);
    assert_eq!(s.health(), Health::Ready);
    assert_eq!(&unseal(&s, &blob, &b).unwrap()[..], KEY);
}

#[test]
fn a_service_that_is_down_fails_closed_with_no_local_key() {
    let mut rig = Rig::new();
    let s = rig.client(1);
    s.register(STORE, 1).unwrap();
    let b = binding(&s, STORE, 1);
    let blob = s.seal(KEY, &b).unwrap();
    rig.stop();
    assert_eq!(s.health(), Health::Unavailable);
    assert_eq!(s.seal(KEY, &b), Err(SealError::Unavailable));
    assert_eq!(unseal(&s, &blob, &b), Err(SealError::Unavailable));
    assert_eq!(
        OperatorSeal::connect_unix(&rig.socket, [1; 16]).unwrap_err(),
        SealError::Unavailable
    );
    // The client holds no KEK: nothing in it can open the blob.
    assert!(!format!("{s:?}").contains("kek"));
}

#[test]
fn garbage_requests_are_refused() {
    let rig = Rig::new();
    let svc = SealService::open_or_create(&rig.dir).unwrap();
    for junk in [
        &b""[..],
        b"\xff\xff",
        b"\x80",
        &codec::encode(&codec::array(vec![codec::uint(99)])),
    ] {
        let r = svc.handle(junk);
        assert_ne!(r, codec::encode(&codec::array(vec![codec::uint(0)])));
    }
}

#[test]
fn a_service_directory_others_can_enter_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let open = root.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(SealService::open_or_create(&open).is_err());
}

#[cfg(feature = "test-defeat-seal-service-binding")]
mod defeat {
    use super::*;

    #[test]
    fn defeat_run_with_no_registry_check_a_revoked_instance_unseals() {
        let mut rig = Rig::new();
        rig.stop();
        rig.start(true);
        let s = rig.client(1);
        s.register(STORE, 1).unwrap();
        let b = binding(&s, STORE, 1);
        let blob = s.seal(KEY, &b).unwrap();
        s.revoke().unwrap();
        // The refusal test above fails here: the revoked instance opens the blob.
        assert_eq!(&unseal(&s, &blob, &b).unwrap()[..], KEY);
    }

    #[test]
    fn defeat_run_with_no_registry_check_another_store_and_a_stale_incarnation_unseal() {
        let mut rig = Rig::new();
        rig.stop();
        rig.start(true);
        let (a, b) = (rig.client(1), rig.client(2));
        a.register(STORE, 1).unwrap();
        b.register(OTHER_STORE, 1).unwrap();
        let blob = b.seal(KEY, &binding(&b, OTHER_STORE, 1)).unwrap();
        assert_eq!(
            &unseal(&a, &blob, &binding(&a, OTHER_STORE, 1)).unwrap()[..],
            KEY
        );
        let old = binding(&a, STORE, 1);
        let blob = a.seal(KEY, &old).unwrap();
        a.rebind(STORE, 2).unwrap();
        assert_eq!(&unseal(&a, &blob, &old).unwrap()[..], KEY);
    }
}
