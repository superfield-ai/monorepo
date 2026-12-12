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
        OperatorSeal::connect_unix(&self.socket, [instance; 16], unsafe { libc::getuid() }).unwrap()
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
        OperatorSeal::connect_unix(&rig.socket, [1; 16], unsafe { libc::getuid() }).unwrap_err(),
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

#[test]
fn a_second_unrevoked_instance_for_the_same_store_and_incarnation_is_refused() {
    let rig = Rig::new();
    let (a, b) = (rig.client(1), rig.client(2));
    a.register(STORE, 1).unwrap();
    let before = fs::read(rig.dir.join(REGISTRY_FILE)).unwrap();
    assert_eq!(b.register(STORE, 1), Err(SealError::DuplicateEnrollment));
    assert_eq!(fs::read(rig.dir.join(REGISTRY_FILE)).unwrap(), before);
    // The rival opens nothing, and the holder still does.
    assert_eq!(
        b.seal(KEY, &binding(&b, STORE, 1)),
        Err(SealError::AuthorizationDenied)
    );
    assert!(a.seal(KEY, &binding(&a, STORE, 1)).is_ok());
    // Another store is unaffected, and a revoked holder frees the slot.
    rig.client(3).register(OTHER_STORE, 1).unwrap();
    a.revoke().unwrap();
    b.register(STORE, 1).unwrap();
}

#[test]
fn a_rebind_onto_an_incarnation_another_instance_holds_is_refused() {
    let rig = Rig::new();
    let (a, b) = (rig.client(1), rig.client(2));
    a.register(STORE, 1).unwrap();
    b.register(STORE, 2).unwrap();
    let before = fs::read(rig.dir.join(REGISTRY_FILE)).unwrap();
    assert_eq!(a.rebind(STORE, 2), Err(SealError::DuplicateEnrollment));
    assert_eq!(fs::read(rig.dir.join(REGISTRY_FILE)).unwrap(), before);
}

#[test]
fn a_restore_replaces_the_abandoned_attempt_and_only_for_a_live_prior() {
    let rig = Rig::new();
    let (prior, first, retry, rival) = (rig.client(1), rig.client(2), rig.client(3), rig.client(4));
    prior.register(STORE, 1).unwrap();
    // The earlier attempt registered at the new incarnation, then failed.
    first.register_restore(STORE, 2, [1; 16]).unwrap();
    let held = fs::read(rig.dir.join(REGISTRY_FILE)).unwrap();
    // A plain register and a restore naming no live prior are refused.
    assert_eq!(
        rival.register(STORE, 2),
        Err(SealError::DuplicateEnrollment)
    );
    assert_eq!(
        rival.register_restore(STORE, 2, [9; 16]),
        Err(SealError::DuplicateEnrollment)
    );
    assert_eq!(
        rival.register_restore(STORE, 2, [2; 16]),
        Err(SealError::DuplicateEnrollment)
    );
    assert_eq!(fs::read(rig.dir.join(REGISTRY_FILE)).unwrap(), held);
    // The retry replaces the first attempt's instance and revokes it.
    retry.register_restore(STORE, 2, [1; 16]).unwrap();
    assert_eq!(
        first.seal(KEY, &binding(&first, STORE, 2)),
        Err(SealError::AuthorizationDenied)
    );
    assert!(retry.seal(KEY, &binding(&retry, STORE, 2)).is_ok());
    // The prior is untouched and still opens its own incarnation.
    assert!(prior.seal(KEY, &binding(&prior, STORE, 1)).is_ok());
    // A restore never replaces a holder of a later incarnation.
    rig.client(5).register_restore(STORE, 3, [1; 16]).unwrap();
    assert_eq!(
        rival.register_restore(STORE, 2, [1; 16]),
        Err(SealError::DuplicateEnrollment)
    );
}

#[cfg(feature = "test-defeat-seal-service-binding")]
mod defeat {
    use super::*;

    #[test]
    fn defeat_run_with_no_enrollment_check_a_rival_registers_for_the_same_store() {
        let mut rig = Rig::new();
        rig.stop();
        rig.start(true);
        let (a, b) = (rig.client(1), rig.client(2));
        a.register(STORE, 1).unwrap();
        // The refusal test above fails here: the rival enrolls and seals.
        b.register(STORE, 1).unwrap();
        assert!(b.seal(KEY, &binding(&b, STORE, 1)).is_ok());
    }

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

/// Review finding L6: a save whose directory sync fails is rolled back on disk
/// as well as in memory, so a restart never finds a registration the caller
/// was told failed. Defeat run: drop the rollback in `save` and the disk keeps
/// the second instance, which fails the assertions on `load_registry`.
#[test]
fn a_failed_directory_sync_rolls_the_registry_back_on_disk_and_in_memory() {
    let rig = Rig::new();
    let dir = rig.dir.clone();
    let svc = SealService::open_or_create(&dir).unwrap();
    let path = dir.join(REGISTRY_FILE);
    let on_disk = || load_registry(&path).unwrap();

    // The first save, which may find no registry on disk, leaves no trace.
    let fresh = rig._root.path().join("fresh");
    fs::create_dir(&fresh).unwrap();
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o700)).unwrap();
    let first = SealService::open_or_create(&fresh).unwrap();
    first.fail_dir_sync.store(true, Ordering::SeqCst);
    assert_eq!(
        first.register(false, [7; 16], STORE, 1, None),
        Err(SealError::Unavailable)
    );
    let left = fresh.join(REGISTRY_FILE);
    assert!(!left.exists() || load_registry(&left).unwrap().is_empty());
    assert!(first.registry.lock().unwrap().is_empty());

    svc.register(false, [1; 16], STORE, 1, None).unwrap();
    svc.fail_dir_sync.store(true, Ordering::SeqCst);
    assert_eq!(
        svc.register(false, [2; 16], OTHER_STORE, 1, None),
        Err(SealError::Unavailable)
    );
    let reg = on_disk();
    assert!(
        reg.contains_key(&[1; 16]),
        "the earlier registration is kept"
    );
    assert!(!reg.contains_key(&[2; 16]), "the disk is ahead of memory");
    assert!(!svc.registry.lock().unwrap().contains_key(&[2; 16]));
    assert!(!dir.join(REGISTRY_PREV_FILE).exists());

    // Once the sync works again the same registration lands everywhere.
    svc.fail_dir_sync.store(false, Ordering::SeqCst);
    svc.register(false, [2; 16], OTHER_STORE, 1, None).unwrap();
    assert!(on_disk().contains_key(&[2; 16]));
    assert!(!dir.join(REGISTRY_PREV_FILE).exists());
}
