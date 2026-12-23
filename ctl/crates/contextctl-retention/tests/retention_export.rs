//! `ctx-retention-export`: a backup is one consistent, manifested copy of a
//! namespace; a restore validates the copy in staging and applies the
//! destination's purge overlay before the restored namespace becomes readable.
//! Imported identities and approvals never stand in for destination authority.

use contextctl::purge::*;
use contextctl::schema::{Identifier, NamespaceId};
use contextctl::sha256_hex;
use contextctl::store::*;
use contextctl_retention::backup::*;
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
        "retention-export-{name}-{}-{}",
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

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

fn open(root: &Path) -> NamespaceStore {
    NamespaceStore::open(root, &ns()).unwrap()
}

/// The purge salt as an operator would hold it in escrow.
fn escrow(live_root: &Path) -> Vec<u8> {
    std::fs::read(live_root.join("ctl").join("purge.salt")).unwrap()
}

fn administrators(context_root: &Path, names: &[&str]) {
    std::fs::create_dir_all(context_root).unwrap();
    std::fs::write(context_root.join(ADMINISTRATORS_FILE), names.join("\n")).unwrap();
}

fn publish_as(
    store: &NamespaceStore,
    principal: &str,
    kind: &str,
    id: &str,
    rev: &str,
    body: &str,
) -> u64 {
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision(kind, id, rev).unwrap(),
            body.as_bytes(),
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: principal.into(),
                request_digest: sha256_hex(format!("{kind}/{id}/{rev}").as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap()
        .commit_seq
}

fn publish(store: &NamespaceStore, kind: &str, id: &str, rev: &str, body: &str) -> u64 {
    publish_as(store, "test", kind, id, rev, body)
}

fn restore_current(
    backup: &Path,
    dest: &Path,
    administrator: &str,
    seal: Option<&[u8]>,
    salt: &[u8],
    overlay: PurgeOverlay,
) -> Result<RestoreReport, BackupError> {
    restore(RestoreRequest {
        backup,
        context_root: dest,
        administrator,
        seal_key: seal,
        salt,
        overlay: Overlay::Current(overlay),
    })
}

fn purge_source(store: &NamespaceStore, source: &str, barrier: &str) {
    let ledger = Ledger::open(store.root()).unwrap();
    let plan = plan(
        store,
        &PurgeSubject {
            source_id: source.into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    commit_barrier(store, &ledger, &plan, barrier, "curator").unwrap();
    erase(store, &ledger, barrier).unwrap();
    finish_if_clean(store, &ledger, barrier).unwrap();
}

#[test]
fn a_backup_round_trips_ids_lineage_heads_policies_and_artifacts() {
    let src = scratch("roundtrip-src");
    let live = open(&src);
    publish(&live, "policies", "p1", "r1", "{\"rule\":1}");
    publish(&live, "sources", "s1", "r1", "source one");
    publish(&live, "sources", "s1", "r2", "source one, revised");
    let artifact = {
        let mut tx = live.begin().unwrap();
        let digest = live.stage_artifact(&mut tx, b"binary\0bytes").unwrap();
        live.commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(b"artifact"),
                ..CommitRequest::default()
            },
        )
        .unwrap();
        digest
    };

    let backup = scratch("roundtrip-backup");
    let manifest = export(&live, &backup, Some(b"operator-seal")).unwrap();
    assert_eq!(manifest.heads["policies/p1"], "r1");
    assert_eq!(manifest.heads["sources/s1"], "r2");
    assert_eq!(manifest.artifacts, vec![artifact.as_str().to_string()]);
    assert_eq!(manifest.last_commit_seq, live.head_commit_seq());
    assert!(
        !backup.join("ctl/purge.salt").exists(),
        "the salt is never copied"
    );

    let dest = scratch("roundtrip-dest");
    administrators(&dest, &["operator"]);
    let report = restore_current(
        &backup,
        &dest,
        "operator",
        Some(b"operator-seal"),
        &escrow(&src),
        export_overlay(&live),
    )
    .unwrap();
    assert_eq!(report.activation, Activation::Live);
    assert_eq!(report.overlay_markers_applied, 0);

    let restored = open(&dest);
    assert_eq!(restored.heads(), live.heads());
    assert_eq!(restored.head_commit_seq(), live.head_commit_seq());
    assert_eq!(restored.last_record_digest(), live.last_record_digest());
    assert_eq!(restored.lineage_digest(), live.lineage_digest());
    let revised = ObjectPath::revision("sources", "s1", "r2").unwrap();
    assert_eq!(
        restored.read_object(&revised).unwrap().as_deref(),
        Some(&b"source one, revised"[..])
    );
    assert_eq!(
        restored.read_artifact(&artifact).unwrap().as_deref(),
        Some(&b"binary\0bytes"[..])
    );
}

#[test]
fn tampered_and_unsealed_backups_are_refused_before_anything_is_activated() {
    let src = scratch("tamper-src");
    let live = open(&src);
    publish(&live, "sources", "s1", "r1", "source one");
    let salt = escrow(&src);
    let dest = scratch("tamper-dest");
    administrators(&dest, &["operator"]);
    let object = "ctl/sources/s1/revisions/r1.jsonl";

    // A changed byte in a copied object.
    let backup = scratch("tamper-bytes");
    export(&live, &backup, Some(b"seal")).unwrap();
    std::fs::write(backup.join(object), b"tampered").unwrap();
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        Some(b"seal"),
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // A file the manifest does not name.
    let backup = scratch("tamper-extra");
    export(&live, &backup, Some(b"seal")).unwrap();
    std::fs::create_dir_all(backup.join("ctl/sources/s9/revisions")).unwrap();
    std::fs::write(backup.join("ctl/sources/s9/revisions/r1.jsonl"), b"{}\n").unwrap();
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        Some(b"seal"),
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // A manifest whose seal was recomputed without the operator key.
    let backup = scratch("tamper-manifest");
    export(&live, &backup, Some(b"seal")).unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(backup.join(MANIFEST_FILE)).unwrap()).unwrap();
    manifest["heads"]["sources/s1"] = serde_json::json!("forged");
    std::fs::write(backup.join(MANIFEST_FILE), manifest.to_string()).unwrap();
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        Some(b"seal"),
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // A sealed backup restored without the key, and with the wrong key.
    let backup = scratch("tamper-key");
    export(&live, &backup, Some(b"seal")).unwrap();
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        None,
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        Some(b"other"),
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // Nothing was activated, and the staging area holds nothing.
    assert!(!dest.join("ctl").exists());
    assert!(!dest.join(STAGING_DIR).exists());
}

#[test]
fn imported_identities_and_approvals_confer_no_destination_rights() {
    let src = scratch("authority-src");
    let live = open(&src);
    // The source journal names a principal that is an administrator at the origin.
    publish_as(&live, "root-admin", "sources", "s1", "r1", "source one");
    let backup = scratch("authority-backup");
    export(&live, &backup, None).unwrap();
    let salt = escrow(&src);
    let overlay = export_overlay(&live);

    let dest = scratch("authority-dest");
    administrators(&dest, &["operator"]);
    let err =
        restore_current(&backup, &dest, "root-admin", None, &salt, overlay.clone()).unwrap_err();
    assert!(matches!(err, BackupError::Refused(_)), "{err}");
    let err = restore_current(&backup, &dest, "", None, &salt, overlay.clone()).unwrap_err();
    assert!(matches!(err, BackupError::Refused(_)), "{err}");
    assert!(!dest.join("ctl").exists());

    restore_current(&backup, &dest, "operator", None, &salt, overlay).unwrap();
    assert!(dest.join("ctl").exists());
}

#[test]
fn an_older_backup_is_not_resurrected_after_purge_and_gc_is_safe_to_rerun() {
    let src = scratch("purge-src");
    let live = open(&src);
    publish(&live, "sources", "secret", "r1", "restricted body");
    publish(&live, "sources", "open", "r1", "open body");
    let backup = scratch("purge-backup");
    export(&live, &backup, None).unwrap();
    let salt = escrow(&src);

    purge_source(&live, "secret", "barrier-1");
    let overlay = export_overlay(&live);
    assert!(!overlay.markers.is_empty());

    // Without an overlay the copy is parked where no reader opens it.
    let parked = scratch("purge-parked");
    administrators(&parked, &["operator"]);
    let report = restore(RestoreRequest {
        backup: &backup,
        context_root: &parked,
        administrator: "operator",
        seal_key: None,
        salt: &salt,
        overlay: Overlay::Restricted,
    })
    .unwrap();
    assert_eq!(report.activation, Activation::Recovery);
    assert!(!parked.join("ctl").exists());
    assert!(parked.join(RECOVERY_DIR).join("ctl").exists());

    // With the current overlay the purged source is withdrawn before reads.
    let dest = scratch("purge-dest");
    administrators(&dest, &["operator"]);
    let report = restore_current(&backup, &dest, "operator", None, &salt, overlay).unwrap();
    assert_eq!(report.activation, Activation::Live);
    assert!(report.overlay_markers_applied > 0);
    assert_eq!(report.erased.objects, 1, "the withdrawn copy is erased");
    assert!(!dest.join("ctl/sources/secret/revisions/r1.jsonl").exists());

    let restored = open(&dest);
    assert!(restored.head("sources/secret").is_none());
    assert!(restored.is_purged("sources/secret/revisions/r1.jsonl"));
    assert_eq!(restored.head("sources/open").as_deref(), Some("r1"));
    assert_eq!(restored.pending_erasures().objects, 0);
}

#[test]
fn an_interrupted_cleanup_is_finished_by_restore_without_resurrection() {
    let src = scratch("interrupted-src");
    let live = open(&src);
    publish(&live, "sources", "secret", "r1", "restricted body");
    let backup = scratch("interrupted-backup");
    export(&live, &backup, None).unwrap();
    let salt = escrow(&src);

    // The barrier commits and cleanup stops before it removes the bytes.
    let ledger = Ledger::open(live.root()).unwrap();
    let plan = plan(
        &live,
        &PurgeSubject {
            source_id: "secret".into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    commit_barrier(&live, &ledger, &plan, "barrier-1", "curator").unwrap();
    assert!(src.join("ctl/sources/secret/revisions/r1.jsonl").exists());
    let overlay = export_overlay(&live);

    let dest = scratch("interrupted-dest");
    administrators(&dest, &["operator"]);
    let report = restore_current(&backup, &dest, "operator", None, &salt, overlay).unwrap();
    assert_eq!(report.erased.objects, 1);
    let restored = open(&dest);
    assert!(restored.head("sources/secret").is_none());
    assert!(restored.is_purged("sources/secret/revisions/r1.jsonl"));
    assert_eq!(restored.pending_erasures().objects, 0);
}

#[test]
fn an_overlay_older_than_the_backup_cannot_stand_in_for_current_purges() {
    let src = scratch("stale-src");
    let live = open(&src);
    publish(&live, "sources", "secret", "r1", "restricted body");
    let stale = export_overlay(&live);
    purge_source(&live, "secret", "barrier-1");
    let backup = scratch("stale-backup");
    export(&live, &backup, None).unwrap();
    let salt = escrow(&src);

    let dest = scratch("stale-dest");
    administrators(&dest, &["operator"]);
    let err = restore_current(&backup, &dest, "operator", None, &salt, stale).unwrap_err();
    assert!(matches!(err, BackupError::Refused(_)), "{err}");
    assert!(!dest.join("ctl").exists());
}

#[test]
fn unsupported_formats_and_changed_published_digests_are_refused() {
    let src = scratch("schema-src");
    let live = open(&src);
    publish(&live, "sources", "s1", "r1", "source one");
    let salt = escrow(&src);
    let dest = scratch("schema-dest");
    administrators(&dest, &["operator"]);

    // A manifest from a schema this build cannot read.
    let backup = scratch("schema-version");
    export(&live, &backup, None).unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(backup.join(MANIFEST_FILE)).unwrap()).unwrap();
    manifest["schema_version"] = serde_json::json!(99);
    std::fs::write(backup.join(MANIFEST_FILE), manifest.to_string()).unwrap();
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        None,
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // A namespace file in a format this build does not read, with its digest updated
    // so only the format check can refuse it.
    let backup = scratch("schema-namespace");
    export(&live, &backup, None).unwrap();
    rewrite_file(&backup, "namespace.jsonl", |_| {
        "{\"namespace\":\"ctl\",\"format_version\":2}\n".to_string()
    });
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        None,
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Invalid(_)), "{err}");

    // A published object whose bytes changed, with the manifest updated to match:
    // the journal's committed digest still refuses it.
    let backup = scratch("schema-digest");
    export(&live, &backup, None).unwrap();
    rewrite_file(&backup, "sources/s1/revisions/r1.jsonl", |_| {
        "{\"changed\":true}\n".to_string()
    });
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        None,
        &salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(
        matches!(err, BackupError::Store(_) | BackupError::Invalid(_)),
        "{err}"
    );

    assert!(!dest.join("ctl").exists());
    assert!(!dest.join(STAGING_DIR).exists());
}

#[test]
fn an_escrow_salt_from_another_lineage_is_refused() {
    let src = scratch("lineage-src");
    let live = open(&src);
    publish(&live, "sources", "s1", "r1", "source one");
    let backup = scratch("lineage-backup");
    export(&live, &backup, None).unwrap();

    let other = scratch("lineage-other");
    let other_store = open(&other);
    drop(other_store);
    let wrong_salt = escrow(&other);

    let dest = scratch("lineage-dest");
    administrators(&dest, &["operator"]);
    let err = restore_current(
        &backup,
        &dest,
        "operator",
        None,
        &wrong_salt,
        export_overlay(&live),
    )
    .unwrap_err();
    assert!(matches!(err, BackupError::Refused(_)), "{err}");
    assert!(!dest.join("ctl").exists());
}

/// Rewrite one file of a backup and update its manifest entry, so the manifest
/// still agrees with the bytes and only deeper checks can refuse them.
fn rewrite_file(backup: &Path, rel: &str, change: impl Fn(&str) -> String) {
    let path = backup.join("ctl").join(rel);
    let new = change(&std::fs::read_to_string(&path).unwrap());
    std::fs::write(&path, &new).unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(backup.join(MANIFEST_FILE)).unwrap()).unwrap();
    for entry in manifest["files"].as_array_mut().unwrap() {
        if entry["path"] == rel {
            entry["digest"] = serde_json::json!(sha256_hex(new.as_bytes()));
            entry["len"] = serde_json::json!(new.len());
        }
    }
    std::fs::write(backup.join(MANIFEST_FILE), manifest.to_string()).unwrap();
}
