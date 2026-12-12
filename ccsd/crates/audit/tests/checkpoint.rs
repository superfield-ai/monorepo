//! The checkpoint service over a real write-once sink (ADR 0031): chain, live
//! head, and the defeat run. One UID, local, advisory.

mod common;
use common::scratch;

use std::os::unix::fs::PermissionsExt;

use ccsd_audit::checkpoint_service::{checkpoint_stream, CheckpointService};
use ccsd_audit::sink::{AuditSink, LocalSink};
use ccsd_core::checkpoint::{
    Checkpoint, CheckpointBody, CheckpointError, CheckpointSigner, CheckpointStore,
};

const STORE: [u8; 16] = [7; 16];

fn body(counter: u64) -> CheckpointBody {
    CheckpointBody {
        store_id: STORE,
        incarnation: 1,
        vault_counter: counter,
        manifest_hash: [counter as u8; 32],
        policy_hash: [1; 32],
        roster_hash: [0; 32],
        audit_seq: counter * 3,
        audit_head: [9; 32],
    }
}

fn service(root: &std::path::Path) -> CheckpointService {
    CheckpointService::new(
        Box::new(LocalSink::open(&root.join("sink")).unwrap()),
        CheckpointSigner::from_seed(&[3; 32]).unwrap(),
        &root.join("head"),
    )
    .unwrap()
}

/// The sink's stream directory is 0500 between appends. The owner can still
/// chmod it: the stronger arrangement is another account, not probed here.
fn remove_object(root: &std::path::Path, seq: u64) {
    let dir = std::fs::read_dir(root.join("sink"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_file(dir.join(format!("{seq:020}.rec"))).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
}

#[test]
fn publish_chains_signs_and_reads_back_the_newest() {
    let root = scratch("ckpt-chain");
    let svc = service(&root);
    assert_eq!(svc.newest(STORE), Ok(None));
    for n in 1..=3 {
        assert_eq!(svc.publish(&body(n)), Ok(n));
    }
    let s = svc.newest(STORE).unwrap().unwrap();
    let c = s.checkpoint().unwrap();
    assert_eq!(c.seq, 3);
    assert_eq!(c.body, body(3));
    assert!(s.verify(&CheckpointSigner::from_seed(&[3; 32]).unwrap().public_key()));
    // A restarted service reads the same chain and continues it.
    let svc = service(&root);
    assert_eq!(svc.newest(STORE).unwrap().unwrap(), s);
    assert_eq!(svc.publish(&body(4)), Ok(4));
    // The sink refuses to change a retained checkpoint through its interface.
    let sink = LocalSink::open(&root.join("sink")).unwrap();
    let st = checkpoint_stream(STORE);
    assert!(sink.overwrite(st, 1, b"x").is_err());
    assert!(sink.delete(st, 1).is_err());
}

#[test]
fn a_stale_sink_snapshot_is_refused_because_the_chain_does_not_match_the_live_head() {
    let root = scratch("ckpt-stale");
    let svc = service(&root);
    for n in 1..=3 {
        svc.publish(&body(n)).unwrap();
    }
    // An older checkpoint file put back: the newest is gone from the sink.
    remove_object(&root, 3);
    assert_eq!(svc.newest(STORE), Err(CheckpointError::Stale));
    // Nothing is added to a stale chain either.
    assert_eq!(svc.publish(&body(4)), Err(CheckpointError::Stale));
    // Every object gone is stale too, not "never published".
    remove_object(&root, 2);
    remove_object(&root, 1);
    assert_eq!(svc.newest(STORE), Err(CheckpointError::Stale));
}

#[test]
fn defeat_run_without_the_head_check_the_stale_snapshot_is_believed() {
    let root = scratch("ckpt-defeat");
    let mut svc = service(&root);
    for n in 1..=3 {
        svc.publish(&body(n)).unwrap();
    }
    remove_object(&root, 3);
    svc.skip_head_check = true;
    // The older checkpoint reads as the newest: the live head is what refuses.
    let c = svc.newest(STORE).unwrap().unwrap().checkpoint().unwrap();
    assert_eq!(c.seq, 2);
    svc.skip_head_check = false;
    assert_eq!(svc.newest(STORE), Err(CheckpointError::Stale));
}

#[test]
fn a_forged_or_gapped_chain_is_invalid() {
    let root = scratch("ckpt-forged");
    let svc = service(&root);
    for n in 1..=3 {
        svc.publish(&body(n)).unwrap();
    }
    // A gap.
    remove_object(&root, 2);
    assert_eq!(svc.newest(STORE), Err(CheckpointError::Invalid));
    // A checkpoint signed by another key is invalid, not merely stale.
    let root = scratch("ckpt-forged2");
    let svc = service(&root);
    svc.publish(&body(1)).unwrap();
    let evil = CheckpointSigner::from_seed(&[4; 32]).unwrap();
    let forged = evil.sign(&Checkpoint {
        seq: 2,
        prev: [0; 32],
        body: body(2),
    });
    let sink = LocalSink::open(&root.join("sink")).unwrap();
    sink.append(checkpoint_stream(STORE), 2, &forged.object())
        .unwrap();
    assert_eq!(svc.newest(STORE), Err(CheckpointError::Invalid));
}

#[test]
fn a_crash_between_the_append_and_the_head_file_catches_up() {
    let root = scratch("ckpt-crash");
    let svc = service(&root);
    svc.publish(&body(1)).unwrap();
    let signer = CheckpointSigner::from_seed(&[3; 32]).unwrap();
    let first = svc.newest(STORE).unwrap().unwrap();
    // The service appended checkpoint 2 and stopped before the head file.
    let two = signer.sign(&Checkpoint {
        seq: 2,
        prev: first.hash(),
        body: body(2),
    });
    LocalSink::open(&root.join("sink"))
        .unwrap()
        .append(checkpoint_stream(STORE), 2, &two.object())
        .unwrap();
    assert_eq!(svc.newest(STORE).unwrap().unwrap(), two);
    assert_eq!(svc.publish(&body(3)), Ok(3));
}

/// Review finding (ccsd-m5-independent-security-review): the service signed and
/// retained any body it was handed, so a lower vault counter published after a
/// higher one became the "newest" checkpoint and let a stale backup pass the
/// freshness check. A publish must never move the counter or the incarnation back.
#[test]
fn a_publish_that_moves_the_counter_or_incarnation_back_is_refused() {
    let root = scratch("ckpt-regress");
    let svc = service(&root);
    svc.publish(&body(5)).unwrap();
    svc.publish(&body(6)).unwrap();
    // A lower counter: the rollback.
    assert_eq!(svc.publish(&body(2)), Err(CheckpointError::Stale));
    // The same counter with another manifest: a fork.
    let mut fork = body(6);
    fork.manifest_hash = [0xee; 32];
    assert_eq!(svc.publish(&fork), Err(CheckpointError::Invalid));
    // The same body again is a retry and is accepted.
    assert!(svc.publish(&body(6)).is_ok());
    // A later incarnation may restart its counter lower: a restore does.
    let mut later = body(3);
    later.incarnation = 2;
    assert!(svc.publish(&later).is_ok());
    // The old incarnation may not publish once the later one has, whatever
    // its counter (review of 11 December 2026, finding C2).
    assert_eq!(svc.publish(&body(2)), Err(CheckpointError::Stale));
    assert_eq!(svc.publish(&body(9)), Err(CheckpointError::Stale));
    // The newest is what was last accepted, never the refused ones.
    let n = svc.newest(STORE).unwrap().unwrap().checkpoint().unwrap();
    assert_eq!((n.body.incarnation, n.body.vault_counter), (2, 3));
}
