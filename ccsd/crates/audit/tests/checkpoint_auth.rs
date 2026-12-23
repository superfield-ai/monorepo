//! Publisher authentication of the checkpoint service (ADR 0031): the kernel
//! UID of the peer, a signature by a pinned core key, the pinned store and a
//! bound on how far a body may move the chain. One UID is available, so a
//! foreign UID is a configured core UID that is not ours, and a second signing
//! key that is not pinned stands for a peer without core's key. Local, advisory.

mod common;
use common::scratch;

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ccsd_audit::checkpoint_service::{CheckpointService, PublisherAuth};
use ccsd_audit::sink::LocalSink;
use ccsd_core::checkpoint::{
    CheckpointBody, CheckpointError, CheckpointSigner, CheckpointStore, RemoteCheckpointStore,
};

const STORE: [u8; 16] = [7; 16];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn body(inc: u64, counter: u64) -> CheckpointBody {
    CheckpointBody {
        store_id: STORE,
        incarnation: inc,
        vault_counter: counter,
        manifest_hash: [counter as u8; 32],
        policy_hash: [1; 32],
        roster_hash: [0; 32],
        audit_seq: counter,
        audit_head: [9; 32],
    }
}

fn core_key() -> Arc<CheckpointSigner> {
    Arc::new(CheckpointSigner::from_seed(&[5; 32]).unwrap())
}

/// A key that is not pinned: a peer that does not hold core's key.
fn other_key() -> Arc<CheckpointSigner> {
    Arc::new(CheckpointSigner::from_seed(&[6; 32]).unwrap())
}

fn auth(core_uid: u32) -> PublisherAuth {
    PublisherAuth {
        core_uid,
        operator_uid: None,
        publisher_key: Some(core_key().public_key()),
        store_id: Some(STORE),
        max_jump: 8,
    }
}

struct Served {
    svc: Arc<CheckpointService>,
    sock: PathBuf,
}

fn serve(root: &Path, a: PublisherAuth, defeat: impl FnOnce(&mut CheckpointService)) -> Served {
    let mut svc = CheckpointService::new(
        Box::new(LocalSink::open(&root.join("sink")).unwrap()),
        CheckpointSigner::from_seed(&[3; 32]).unwrap(),
        &root.join("head"),
    )
    .unwrap()
    .with_auth(a);
    defeat(&mut svc);
    let svc = Arc::new(svc);
    let sock = root.join("k.sock");
    let listener: UnixListener = ccsd_peercred::bind_private(&sock).unwrap();
    let s = Arc::clone(&svc);
    std::thread::spawn(move || {
        let _ = s.serve(&listener);
    });
    Served { svc, sock }
}

fn client(s: &Served, key: Option<Arc<CheckpointSigner>>) -> RemoteCheckpointStore {
    let c = RemoteCheckpointStore::new(&s.sock);
    match key {
        Some(k) => c.with_publisher(k),
        None => c,
    }
}

fn newest_counter(s: &Served) -> Option<u64> {
    s.svc
        .newest(STORE)
        .unwrap()
        .map(|c| c.checkpoint().unwrap().body.vault_counter)
}

#[test]
fn the_core_uid_with_the_pinned_key_publishes_and_reads() {
    let root = scratch("auth-ok");
    let s = serve(&root, auth(me()), |_| {});
    let c = client(&s, Some(core_key()));
    assert_eq!(c.publish(&body(1, 1)), Ok(1));
    assert_eq!(c.publish(&body(1, 2)), Ok(2));
    assert_eq!(newest_counter(&s), Some(2));
    assert!(c.newest(STORE).unwrap().is_some());
}

#[test]
fn a_foreign_uid_cannot_publish_or_read_and_the_chain_is_unchanged() {
    let root = scratch("auth-uid");
    let s = serve(&root, auth(me()), |_| {});
    assert_eq!(client(&s, Some(core_key())).publish(&body(1, 1)), Ok(1));
    // The service now pins a core UID that is not ours: every connection here
    // is a foreign peer.
    let root2 = scratch("auth-uid-foreign");
    let f = serve(&root2, auth(me() + 1), |_| {});
    let c = client(&f, Some(core_key()));
    assert_eq!(c.publish(&body(1, 7)), Err(CheckpointError::Invalid));
    assert_eq!(c.newest(STORE), Err(CheckpointError::Invalid));
    assert_eq!(newest_counter(&f), None);
}

#[test]
fn the_operator_uid_may_read_and_never_publish() {
    let root = scratch("auth-op");
    let mut a = auth(me() + 1);
    a.operator_uid = Some(me());
    let s = serve(&root, a, |_| {});
    let c = client(&s, Some(core_key()));
    assert_eq!(c.publish(&body(1, 1)), Err(CheckpointError::Invalid));
    assert_eq!(c.newest(STORE), Ok(None));
}

#[test]
fn a_publish_without_the_pinned_key_is_refused() {
    let root = scratch("auth-sig");
    let s = serve(&root, auth(me()), |_| {});
    assert_eq!(client(&s, Some(core_key())).publish(&body(1, 1)), Ok(1));
    // Unsigned, and signed by a second key that is not pinned: same UID, so
    // only the signature stops them.
    assert_eq!(
        client(&s, None).publish(&body(1, 2)),
        Err(CheckpointError::Invalid)
    );
    assert_eq!(
        client(&s, Some(other_key())).publish(&body(1, 2)),
        Err(CheckpointError::Invalid)
    );
    assert_eq!(newest_counter(&s), Some(1));
}

#[test]
fn a_body_that_jumps_further_than_the_journal_could_is_refused() {
    let root = scratch("auth-jump");
    let s = serve(&root, auth(me()), |_| {});
    let c = client(&s, Some(core_key()));
    // A fresh chain may not start high, and the store is pinned.
    assert_eq!(
        c.publish(&body(1, 1_000_000)),
        Err(CheckpointError::Invalid)
    );
    let mut other = body(1, 1);
    other.store_id = [8; 16];
    assert_eq!(c.publish(&other), Err(CheckpointError::Invalid));
    assert_eq!(c.publish(&body(1, 1)), Ok(1));
    assert_eq!(c.publish(&body(1, 9)), Ok(2));
    assert_eq!(c.publish(&body(1, 9 + 9)), Err(CheckpointError::Invalid));
    assert_eq!(c.publish(&body(3, 10)), Err(CheckpointError::Invalid));
    assert_eq!(newest_counter(&s), Some(9));
    // The review's rule stays: a lower counter is stale.
    assert_eq!(c.publish(&body(1, 3)), Err(CheckpointError::Stale));
    assert_eq!(s.svc.publish(&body(1, 3)), Err(CheckpointError::Stale));
    assert_eq!(c.publish(&body(2, 10)), Ok(3));
}

/// Review of 11 December 2026, finding C1: a later incarnation that starts at
/// a lower counter would reset the freshness floor, so every old backup would
/// pass. A proven restore always starts above the newest counter.
#[test]
fn a_later_incarnation_may_not_lower_the_counter() {
    let root = scratch("auth-reset");
    let s = serve(&root, auth(me()), |_| {});
    let c = client(&s, Some(core_key()));
    assert_eq!(c.publish(&body(1, 1)), Ok(1));
    assert_eq!(c.publish(&body(1, 5)), Ok(2));
    assert_eq!(c.publish(&body(2, 0)), Err(CheckpointError::Stale));
    assert_eq!(c.publish(&body(2, 5)), Err(CheckpointError::Stale));
    assert_eq!(newest_counter(&s), Some(5), "the floor stays");
    // The restore's own commit: the backup's counter plus one.
    assert_eq!(c.publish(&body(2, 6)), Ok(3));
}

#[cfg(feature = "test-defeat-checkpoint-auth")]
#[test]
fn defeat_run_without_the_peer_check_a_foreign_publish_raises_the_counter() {
    let root = scratch("auth-defeat-uid");
    let s = serve(&root, auth(me() + 1), |svc| svc.skip_peer_check = true);
    assert_eq!(client(&s, Some(core_key())).publish(&body(1, 5)), Ok(1));
    assert_eq!(newest_counter(&s), Some(5), "the foreign publish landed");
}

#[cfg(feature = "test-defeat-checkpoint-auth")]
#[test]
fn defeat_run_without_the_signature_check_an_unpinned_key_publishes() {
    let root = scratch("auth-defeat-sig");
    let s = serve(&root, auth(me()), |svc| svc.skip_signature_check = true);
    assert_eq!(client(&s, Some(other_key())).publish(&body(1, 5)), Ok(1));
    assert_eq!(newest_counter(&s), Some(5), "the unpinned key landed");
}

#[test]
fn a_hardened_service_needs_the_core_uid_and_the_pinned_key() {
    let root = scratch("auth-hardened");
    let seed = root.join("seed");
    std::fs::write(&seed, "03".repeat(32)).unwrap();
    std::fs::set_permissions(&seed, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let run = |extra: &[&str]| {
        std::process::Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-checkpoint-store")
                .unwrap()
                .leak(),
        )
        .args(["--sink", "/nonexistent", "--head-dir"])
        .arg(root.join("head"))
        .arg("--seed-file")
        .arg(&seed)
        .arg("--socket")
        .arg(root.join("h.sock"))
        .arg("--hardened")
        .args(extra)
        .output()
        .unwrap()
    };
    let none = run(&[]);
    assert_eq!(none.status.code(), Some(2));
    let uid_only = run(&["--core-uid", "1000"]);
    assert_eq!(uid_only.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&uid_only.stderr).contains("--publisher-key"));
}

/// Review of 11 December 2026, finding C2: an old writer (incarnation 1) that
/// keeps publishing after the restored store (incarnation 2) did is refused
/// whatever its counter, so it never becomes newest.
#[test]
fn an_older_incarnation_may_not_publish_after_a_newer_one() {
    let root = scratch("auth-old-inc");
    let s = serve(&root, auth(me()), |_| {});
    let c = client(&s, Some(core_key()));
    assert_eq!(c.publish(&body(1, 4)), Ok(1));
    // The restore's own commit: the backup's counter plus one.
    assert_eq!(c.publish(&body(2, 5)), Ok(2));
    // The fenced-out writer goes on committing at incarnation 1.
    assert_eq!(c.publish(&body(1, 5)), Err(CheckpointError::Stale));
    assert_eq!(c.publish(&body(1, 6)), Err(CheckpointError::Stale));
    let n = s.svc.newest(STORE).unwrap().unwrap().checkpoint().unwrap();
    assert_eq!((n.body.incarnation, n.body.vault_counter), (2, 5));
    assert_eq!(c.publish(&body(2, 6)), Ok(3));
}

/// Review of 11 December 2026, finding C3: a client pinned to the service's
/// UID sends nothing to a socket held by another UID. One UID is available,
/// so the foreign service is a pin that is not ours.
#[test]
fn a_client_pinned_to_another_uid_refuses_the_service() {
    let root = scratch("auth-peer-pin");
    let s = serve(&root, auth(me()), |_| {});
    let foreign = client(&s, Some(core_key())).with_peer_uid(me() + 1);
    assert_eq!(foreign.publish(&body(1, 1)), Err(CheckpointError::Invalid));
    assert_eq!(foreign.newest(STORE), Err(CheckpointError::Invalid));
    assert_eq!(newest_counter(&s), None, "nothing reached the service");
    let pinned = client(&s, Some(core_key())).with_peer_uid(me());
    assert_eq!(pinned.publish(&body(1, 1)), Ok(1));
    assert!(pinned.newest(STORE).unwrap().is_some());
}
