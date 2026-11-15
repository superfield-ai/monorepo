//! Library tests of the seal service's own KEK rotation (ADR 0037). The
//! process tests with the real binaries and kills at each step are in
//! `tests/seal_service_kek_rotation_process.rs`.

use super::*;
use std::sync::Arc;

const STORE: [u8; 16] = [1; 16];
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

/// A transport that calls the service in this process.
struct Direct(Arc<SealService>);

impl Transport for Direct {
    fn call(&self, request: &[u8]) -> Result<Vec<u8>, SealError> {
        Ok(self.0.handle(request))
    }
}

fn dir() -> (tempfile::TempDir, PathBuf) {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    fs::create_dir_all(&base).unwrap();
    let t = tempfile::Builder::new()
        .prefix("osr-")
        .tempdir_in(&base)
        .unwrap();
    fs::set_permissions(t.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let d = t.path().join("svc");
    fs::create_dir(&d).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
    (t, d)
}

fn client(svc: &Arc<SealService>, instance: u8) -> OperatorSeal {
    OperatorSeal::connect(Box::new(Direct(Arc::clone(svc))), [instance; 16]).unwrap()
}

fn staged_client(svc: &Arc<SealService>, instance: u8) -> OperatorSeal {
    let mut s = client(svc, instance);
    assert!(s.staged != 0);
    s.pin_staged(s.staged);
    s
}

fn binding(s: &OperatorSeal) -> Binding {
    Binding {
        store_id: STORE,
        store_incarnation: 1,
        key_id: [9; 16],
        epoch: s.epoch(),
        config_digest: s.config_digest(),
    }
}

fn admin(svc: &Arc<SealService>) -> ServiceAdmin {
    ServiceAdmin {
        transport: Box::new(Direct(Arc::clone(svc))),
    }
}

#[test]
fn the_service_opens_both_keks_and_promote_waits_for_every_instance() {
    let (_t, d) = dir();
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    let (a, b) = (client(&svc, 1), client(&svc, 2));
    a.register(STORE, 1).unwrap();
    b.register([2; 16], 1).unwrap();
    let old_blob = a.seal(KEY, &binding(&a)).unwrap();
    // Nothing staged: a mark and a promote are refused.
    assert_eq!(a.mark_rewrapped(), Err(SealError::InvalidBinding));
    assert_eq!(admin(&svc).promote(2), Err(SealError::RotationState));
    assert_eq!(admin(&svc).stage().unwrap(), 2);
    // Both KEKs open: the old blob under epoch one, a new one under epoch two.
    let sa = staged_client(&svc, 1);
    let new_blob = sa.seal(KEY, &binding(&sa)).unwrap();
    assert_eq!(
        &*sa.unseal(&new_blob, &binding(&sa), &UnsealAuth::core())
            .unwrap(),
        KEY
    );
    assert_eq!(
        &*a.unseal(&old_blob, &binding(&a), &UnsealAuth::core())
            .unwrap(),
        KEY
    );
    // The blob of one epoch does not open under the other.
    let mut cross = binding(&sa);
    cross.epoch = a.epoch();
    cross.config_digest = a.config_digest();
    assert!(sa.unseal(&new_blob, &cross, &UnsealAuth::core()).is_err());
    // Only A is marked, so the promote is refused and moves nothing.
    sa.mark_rewrapped().unwrap();
    assert_eq!(admin(&svc).promote(2), Err(SealError::RotationIncomplete));
    assert_eq!(admin(&svc).status().unwrap().waiting_instances, 1);
    // A revoked instance does not hold the promote.
    b.revoke().unwrap();
    admin(&svc).promote(2).unwrap();
    admin(&svc).promote(2).unwrap();
    // Promoted: epoch two is current, epoch one opens nothing.
    let after = client(&svc, 1);
    assert_eq!(after.epoch(), 2);
    assert!(a
        .unseal(&old_blob, &binding(&a), &UnsealAuth::core())
        .is_err());
    assert_eq!(
        &*after
            .unseal(&new_blob, &binding(&after), &UnsealAuth::core())
            .unwrap(),
        KEY
    );
    // The retired KEK waits for its erase. A second stage is refused until then.
    assert_eq!(admin(&svc).stage(), Err(SealError::RotationState));
    assert!(admin(&svc).erase_retired().unwrap());
    assert!(!admin(&svc).erase_retired().unwrap());
    assert_eq!(admin(&svc).stage().unwrap(), 3);
}

#[test]
fn a_restart_keeps_the_stage_and_the_marks() {
    let (_t, d) = dir();
    {
        let svc = Arc::new(SealService::open_or_create(&d).unwrap());
        client(&svc, 1).register(STORE, 1).unwrap();
        admin(&svc).stage().unwrap();
        staged_client(&svc, 1).mark_rewrapped().unwrap();
    }
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    let st = admin(&svc).status().unwrap();
    assert_eq!(
        (st.current_epoch, st.staged_epoch, st.waiting_instances),
        (1, 2, 0)
    );
    admin(&svc).promote(2).unwrap();
}

#[test]
fn a_cut_stage_is_discarded_and_a_cut_promote_is_finished() {
    // A staged file of the wrong size was cut inside stage: no mark names it.
    let (_t, d) = dir();
    drop(SealService::open_or_create(&d).unwrap());
    fs::write(d.join(KEK_NEXT_FILE), b"cut").unwrap();
    fs::set_permissions(d.join(KEK_NEXT_FILE), fs::Permissions::from_mode(0o600)).unwrap();
    let svc = SealService::open_or_create(&d).unwrap();
    assert!(!d.join(KEK_NEXT_FILE).exists());
    assert_eq!(admin(&Arc::new(svc)).status().unwrap().staged_epoch, 0);

    // A promote cut between its two renames: no KEK, a staged and a retired
    // file. The start finishes it and never makes a fresh KEK.
    let (_t, d) = dir();
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    client(&svc, 1).register(STORE, 1).unwrap();
    let old = fs::read(d.join(KEK_FILE)).unwrap();
    admin(&svc).stage().unwrap();
    let next = fs::read(d.join(KEK_NEXT_FILE)).unwrap();
    drop(svc);
    fs::rename(d.join(KEK_FILE), d.join(KEK_RETIRED_FILE)).unwrap();
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    assert_eq!(fs::read(d.join(KEK_FILE)).unwrap(), next);
    assert_eq!(fs::read(d.join(KEK_RETIRED_FILE)).unwrap(), old);
    let st = admin(&svc).status().unwrap();
    assert_eq!(
        (st.current_epoch, st.staged_epoch, st.retired_waiting),
        (2, 0, true)
    );
}

#[test]
fn a_registry_from_before_marks_loads_with_no_mark() {
    let (_t, d) = dir();
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    client(&svc, 1).register(STORE, 1).unwrap();
    drop(svc);
    // Rewrite the registry in the four-field form.
    let rows = codec::array(vec![codec::array(vec![
        codec::bytes(&[1; 16]),
        codec::bytes(&STORE),
        codec::uint(1),
        codec::uint(0),
    ])]);
    let path = d.join(REGISTRY_FILE);
    fs::write(&path, codec::encode(&rows)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let svc = Arc::new(SealService::open_or_create(&d).unwrap());
    admin(&svc).stage().unwrap();
    assert_eq!(admin(&svc).status().unwrap().waiting_instances, 1);
}
