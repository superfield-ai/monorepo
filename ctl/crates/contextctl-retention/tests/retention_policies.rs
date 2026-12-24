//! `ctx-retention-export`: source, projection, delivery and execution
//! retention age independently, never past a head, a read pin, a caller pin or
//! a pending retry epoch, and report what they deleted, what expired and what
//! evidence is unavailable. Expiry survives an interrupted cleanup and a
//! restore of an older backup.

use contextctl::schema::{Identifier, NamespaceId};
use contextctl::sha256_hex;
use contextctl::store::*;
use contextctl_retention::backup::*;
use contextctl_retention::retention::*;
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!(
        "retention-policies-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(root: &Path) -> NamespaceStore {
    NamespaceStore::open(root, &NamespaceId::new("ctl").unwrap()).unwrap()
}

fn publish(store: &NamespaceStore, kind: &str, id: &str, rev: &str) -> u64 {
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision(kind, id, rev).unwrap(),
            format!("{{\"{kind}\":\"{id}/{rev}\"}}\n").as_bytes(),
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(format!("{kind}/{id}/{rev}").as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap()
        .commit_seq
}

fn rev(kind: &str, id: &str, rev: &str) -> String {
    format!("{kind}/{id}/revisions/{rev}.jsonl")
}

fn readable(store: &NamespaceStore, kind: &str, id: &str, r: &str) -> bool {
    store
        .read_object(&ObjectPath::revision(kind, id, r).unwrap())
        .unwrap()
        .is_some()
}

fn keep_latest(n: usize) -> RetentionPolicy {
    RetentionPolicy {
        keep_latest: Some(n),
        max_age_commits: None,
    }
}

#[test]
fn each_class_ages_under_its_own_policy_and_deletion_is_reported() {
    let root = scratch("classes");
    let store = open(&root);
    for r in ["r1", "r2", "r3"] {
        publish(&store, "sources", "s1", r);
    }
    for r in ["r1", "r2"] {
        publish(&store, "projections", "p1", r);
        publish(&store, "deliveries", "d1", r);
    }
    publish(&store, "templates", "t1", "r1");
    publish(&store, "templates", "t1", "r2");

    let policies = RetentionPolicies::from([
        (RetentionClass::Source, keep_latest(1)),
        (RetentionClass::Delivery, keep_latest(0)),
    ]);
    let report = run(&store, &policies, &RetentionPins::default(), "operator").unwrap();

    assert_eq!(
        report.plan.classes[&RetentionClass::Source].expired,
        vec![rev("sources", "s1", "r1")]
    );
    assert_eq!(
        report.plan.classes[&RetentionClass::Delivery].expired,
        vec![rev("deliveries", "d1", "r1")]
    );
    assert!(!report
        .plan
        .classes
        .contains_key(&RetentionClass::Projection));
    assert!(report.expiry_commit.is_some());
    assert_eq!(report.erased.objects, 2);
    assert_eq!(report.pending_erasures, EraseReport::default());
    assert!(report.unavailable_evidence.is_empty());

    assert!(!readable(&store, "sources", "s1", "r1"));
    assert!(!root.join("ctl").join(rev("sources", "s1", "r1")).exists());
    assert!(readable(&store, "sources", "s1", "r2"));
    assert!(readable(&store, "sources", "s1", "r3"));
    assert!(!readable(&store, "deliveries", "d1", "r1"));
    assert!(
        readable(&store, "projections", "p1", "r1"),
        "no projection policy"
    );
    assert!(
        readable(&store, "templates", "t1", "r1"),
        "configuration never ages"
    );
    assert_eq!(store.head("deliveries/d1").as_deref(), Some("r2"));

    let snapshot = store.snapshot();
    assert_eq!(
        evidence_status(&store, &snapshot, &rev("sources", "s1", "r1")),
        EvidenceStatus::Withdrawn
    );
    assert_eq!(
        evidence_status(&store, &snapshot, &rev("sources", "s1", "r2")),
        EvidenceStatus::Available
    );

    // Running again changes nothing and commits nothing.
    let again = run(&store, &policies, &RetentionPins::default(), "operator").unwrap();
    assert_eq!(again.expiry_commit, None);
    assert_eq!(again.erased, EraseReport::default());
}

#[test]
fn age_bounds_and_count_bounds_must_both_be_passed() {
    let store = open(&scratch("age"));
    publish(&store, "sources", "s1", "r1");
    publish(&store, "sources", "s1", "r2");
    publish(&store, "sources", "s1", "r3");
    for i in 0..5 {
        publish(&store, "records", &format!("filler{i}"), "r1");
    }
    publish(&store, "sources", "s1", "r4");
    // Head is commit 9: r1 (1) and r2 (2) are older than 6 commits, r3 (3) is
    // exactly 6 behind and stays.
    let policies = RetentionPolicies::from([(
        RetentionClass::Source,
        RetentionPolicy {
            keep_latest: Some(0),
            max_age_commits: Some(6),
        },
    )]);
    let plan = plan(&store, &policies, &RetentionPins::default()).unwrap();
    assert_eq!(
        plan.classes[&RetentionClass::Source].expired,
        vec![rev("sources", "s1", "r2"), rev("sources", "s1", "r1")]
    );
}

#[test]
fn read_pins_and_caller_pins_hold_revisions_until_released() {
    let store = open(&scratch("pins"));
    publish(&store, "sources", "s1", "r1");
    publish(&store, "projections", "p1", "r1");
    let pin = store.pin_read("reader-1");
    publish(&store, "sources", "s1", "r2");
    publish(&store, "sources", "s1", "r3");
    publish(&store, "projections", "p1", "r2");

    let policies = RetentionPolicies::from([
        (RetentionClass::Source, keep_latest(0)),
        (RetentionClass::Projection, keep_latest(0)),
    ]);
    let pins = RetentionPins {
        revisions: [rev("projections", "p1", "r1")].into(),
        epochs: Default::default(),
    };
    let report = run(&store, &policies, &pins, "operator").unwrap();
    let sources = &report.plan.classes[&RetentionClass::Source];
    assert_eq!(sources.expired, vec![rev("sources", "s1", "r2")]);
    assert_eq!(
        sources.kept,
        vec![(rev("sources", "s1", "r1"), KeptBecause::ReadPin)]
    );
    assert_eq!(
        report.plan.classes[&RetentionClass::Projection].kept,
        vec![(rev("projections", "p1", "r1"), KeptBecause::Pinned)]
    );
    assert!(readable(&store, "sources", "s1", "r1"));
    assert!(readable(&store, "projections", "p1", "r1"));

    store.release_pin(&pin);
    let report = run(&store, &policies, &RetentionPins::default(), "operator").unwrap();
    assert_eq!(report.erased.objects, 2);
    assert!(!readable(&store, "sources", "s1", "r1"));
    assert!(!readable(&store, "projections", "p1", "r1"));
}

fn commit_keyed(store: &NamespaceStore, epoch: u64, key: &str, intent: Option<&str>) -> CommitAck {
    let tx = store.begin().unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "executor".into(),
                idempotency: Some(IdempotencyKey {
                    epoch,
                    key: key.into(),
                }),
                request_digest: sha256_hex(key.as_bytes()),
                outbox: intent
                    .map(|id| OutboxIntent {
                        intent_id: id.into(),
                        payload: serde_json::json!({}),
                        epoch: Some(epoch),
                    })
                    .into_iter()
                    .collect(),
                result: serde_json::json!({ "key": key }),
                ..CommitRequest::default()
            },
        )
        .unwrap()
}

#[test]
fn execution_retention_never_retires_a_pending_retry_epoch_even_across_restore() {
    let src = scratch("epochs-src");
    let store = open(&src);
    for _ in 0..4 {
        store.issue_epoch();
    }
    commit_keyed(&store, 1, "op-pending", Some("intent-1"));
    commit_keyed(&store, 2, "op-done", None);
    commit_keyed(&store, 3, "op-held", None);

    let policies = RetentionPolicies::from([(RetentionClass::Execution, keep_latest(0))]);
    let pins = RetentionPins {
        revisions: Default::default(),
        epochs: [3].into(),
    };
    let report = run(&store, &policies, &pins, "operator").unwrap();
    assert_eq!(report.retired_epochs, vec![2]);
    assert_eq!(report.plan.pinned_epochs, vec![1, 3]);

    // The pending operation's retry still answers with its original result.
    let retry = commit_keyed(&store, 1, "op-pending", Some("intent-1"));
    assert!(retry.replayed);
    // The retired epoch's keys are expired, never silently re-run.
    let tx = store.begin().unwrap();
    let err = store
        .commit(
            tx,
            CommitRequest {
                principal: "executor".into(),
                idempotency: Some(IdempotencyKey {
                    epoch: 2,
                    key: "op-done".into(),
                }),
                request_digest: sha256_hex(b"op-done"),
                ..CommitRequest::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, StoreError::ExpiredEpoch { epoch: 2 }),
        "{err}"
    );

    // Backup and restore keep the pinned retry identity and the retirement.
    let backup = scratch("epochs-backup");
    export(&store, &backup, None).unwrap();
    let overlay = export_overlay(&store);
    let salt = std::fs::read(src.join("ctl/purge.salt")).unwrap();
    drop(store);
    let dest = scratch("epochs-dest");
    std::fs::write(dest.join(ADMINISTRATORS_FILE), "operator\n").unwrap();
    restore(RestoreRequest {
        backup: &backup,
        context_root: &dest,
        administrator: "operator",
        seal_key: None,
        salt: &salt,
        overlay: Overlay::Current(overlay),
    })
    .unwrap();
    let restored = open(&dest);
    assert_eq!(restored.pending_outbox().len(), 1);
    assert!(
        restored.current_epoch() >= 3,
        "issued epochs are not reissued"
    );
    assert!(restored.retired_epochs().contains(&2));
    let retry = commit_keyed(&restored, 1, "op-pending", Some("intent-1"));
    assert!(retry.replayed);
    // The restored copy's retention still honours the pending intent.
    let report = run(&restored, &policies, &RetentionPins::default(), "operator").unwrap();
    assert!(!report.retired_epochs.contains(&1));
    assert!(report.plan.pinned_epochs.contains(&1));
}

#[test]
fn an_interrupted_expiry_never_resurrects_and_an_older_backup_stays_expired() {
    let src = scratch("interrupt-src");
    let store = open(&src);
    publish(&store, "sources", "s1", "r1");
    publish(&store, "sources", "s1", "r2");
    let backup = scratch("interrupt-backup");
    export(&store, &backup, None).unwrap();
    let salt = std::fs::read(src.join("ctl/purge.salt")).unwrap();

    let policies = RetentionPolicies::from([(RetentionClass::Source, keep_latest(0))]);
    let plan = plan(&store, &policies, &RetentionPins::default()).unwrap();
    commit_expiry(&store, &plan, "operator").unwrap();
    // Stop before erasure: the bytes remain, the revision is already unreadable.
    drop(store);
    assert!(src.join("ctl").join(rev("sources", "s1", "r1")).exists());
    let store = open(&src);
    assert!(!readable(&store, "sources", "s1", "r1"));
    assert_eq!(store.pending_erasures().objects, 1);

    // The backup taken before expiry, restored under the current overlay, does
    // not bring the expired revision back.
    let dest = scratch("interrupt-dest");
    std::fs::write(dest.join(ADMINISTRATORS_FILE), "operator\n").unwrap();
    let restored = restore(RestoreRequest {
        backup: &backup,
        context_root: &dest,
        administrator: "operator",
        seal_key: None,
        salt: &salt,
        overlay: Overlay::Current(export_overlay(&store)),
    })
    .unwrap();
    assert_eq!(restored.erased.objects, 1);
    assert!(!dest.join("ctl").join(rev("sources", "s1", "r1")).exists());
    let copy = open(&dest);
    assert!(!readable(&copy, "sources", "s1", "r1"));
    assert!(readable(&copy, "sources", "s1", "r2"));

    // The next run finishes the cleanup without committing a second expiry.
    let report = run(&store, &policies, &RetentionPins::default(), "operator").unwrap();
    assert_eq!(report.expiry_commit, None);
    assert_eq!(report.erased.objects, 1);
    assert_eq!(report.pending_erasures, EraseReport::default());
}

#[test]
fn missing_retained_evidence_is_reported_as_unavailable() {
    let root = scratch("unavailable");
    let store = open(&root);
    publish(&store, "sources", "s1", "r1");
    std::fs::remove_file(root.join("ctl").join(rev("sources", "s1", "r1"))).unwrap();
    let report = run(
        &store,
        &RetentionPolicies::new(),
        &RetentionPins::default(),
        "operator",
    )
    .unwrap();
    assert_eq!(
        report.unavailable_evidence,
        vec![rev("sources", "s1", "r1")]
    );
    assert_eq!(
        evidence_status(&store, &store.snapshot(), &rev("sources", "s1", "nope")),
        EvidenceStatus::Unknown
    );
}

#[test]
fn backups_expire_by_age_and_report_what_they_still_hold_that_was_withdrawn() {
    let src = scratch("backups-src");
    let store = open(&src);
    publish(&store, "sources", "s1", "r1");
    let backups = scratch("backups");
    export(&store, &backups.join("old"), None).unwrap();
    for i in 0..3 {
        publish(&store, "records", &format!("f{i}"), "r1");
    }
    publish(&store, "sources", "s1", "r2");
    export(&store, &backups.join("new"), None).unwrap();
    // A backup of another namespace lineage is never touched.
    let other = scratch("backups-other");
    export(&open(&other), &backups.join("foreign"), None).unwrap();

    let policies = RetentionPolicies::from([(RetentionClass::Source, keep_latest(0))]);
    run(&store, &policies, &RetentionPins::default(), "operator").unwrap();

    let report = expire_backups(
        &store,
        &backups,
        &BackupPolicy {
            max_age_commits: Some(3),
        },
    )
    .unwrap();
    assert_eq!(report.len(), 2);
    let old = report.iter().find(|b| b.path.ends_with("old")).unwrap();
    let new = report.iter().find(|b| b.path.ends_with("new")).unwrap();
    assert!(old.deleted);
    assert!(!backups.join("old").exists());
    assert!(!new.deleted);
    assert_eq!(
        new.withdrawn_files, 1,
        "the expired r1 is still in the copy"
    );
    assert!(backups.join("foreign").exists());
}

#[test]
fn a_restore_activates_the_next_namespace_generation() {
    let src = scratch("generation-src");
    let store = open(&src);
    publish(&store, "sources", "s1", "r1");
    let backup = scratch("generation-backup");
    let manifest = export(&store, &backup, None).unwrap();
    assert_eq!(manifest.generation, 1);
    let salt = std::fs::read(src.join("ctl/purge.salt")).unwrap();

    let dest = scratch("generation-dest");
    std::fs::write(dest.join(ADMINISTRATORS_FILE), "operator\n").unwrap();
    let report = restore(RestoreRequest {
        backup: &backup,
        context_root: &dest,
        administrator: "operator",
        seal_key: None,
        salt: &salt,
        overlay: Overlay::Current(export_overlay(&store)),
    })
    .unwrap();
    assert_eq!(report.generation, 2);
    assert_eq!(namespace_generation(&dest.join("ctl")), 2);

    let restored = open(&dest);
    let again = scratch("generation-again");
    assert_eq!(export(&restored, &again, None).unwrap().generation, 2);

    // A manifest claiming a generation its namespace file does not record is refused.
    let mut forged: serde_json::Value =
        serde_json::from_slice(&std::fs::read(again.join(MANIFEST_FILE)).unwrap()).unwrap();
    forged["generation"] = serde_json::json!(7);
    std::fs::write(again.join(MANIFEST_FILE), forged.to_string()).unwrap();
    let dest2 = scratch("generation-dest2");
    std::fs::write(dest2.join(ADMINISTRATORS_FILE), "operator\n").unwrap();
    let err = restore(RestoreRequest {
        backup: &again,
        context_root: &dest2,
        administrator: "operator",
        seal_key: None,
        salt: &salt,
        overlay: Overlay::Current(export_overlay(&restored)),
    })
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");
    assert!(!dest2.join("ctl").exists());
}
