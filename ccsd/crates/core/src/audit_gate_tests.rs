//! Every operation of core that grants authority or releases a secret is
//! behind the audit deadline gate, and a new one cannot be added without a
//! decision (ADR 0032, feature
//! `ccsd-m5-audit-deadline-gates-complete-and-restart-shipping`).
//!
//! The test reads core's own source. It lists every `pub fn` of every
//! `impl Runtime` block and demands that each is in exactly one of two tables:
//! [`GATED`] (the function's body must reach `audit_gate`, or a function that
//! does) or [`EXEMPT`] (with the reason it grants nothing). The daemon's two
//! signing paths, which run outside the runtime, are checked by their dispatch
//! arms. A function in neither table fails the test, and so does a gated one
//! whose gate was removed.

use std::collections::BTreeSet;
use std::path::PathBuf;

/// (file, function, the token the body must contain).
const GATED: &[(&str, &str, &str)] = &[
    ("runtime.rs", "prepare_session", "audit_gate"),
    ("runtime.rs", "bind_session", "bind_prepared"),
    ("runtime.rs", "bind_prepared", "audit_gate"),
    ("runtime.rs", "authorize_use", "audit_gate"),
    ("runtime.rs", "renew_session", "audit_gate"),
    ("runtime.rs", "operator_renew_session", "renew_session"),
    (
        "operator_ops.rs",
        "operator_bind_session",
        "prepare_session",
    ),
    ("db_ops.rs", "authorize_db_connection", "proxy_gate"),
    (
        "db_ops.rs",
        "reauthorize_db_connection_timed",
        "reauthorize_stream",
    ),
    ("proxy_ops.rs", "authorize_proxy_request", "proxy_gate"),
    (
        "proxy_ops.rs",
        "reauthorize_proxy_stream",
        "reauthorize_stream",
    ),
    ("provider_ops.rs", "begin_mint", "audit_gate"),
    ("custody.rs", "release_to_broker", "audit_gate"),
    ("static_secret.rs", "release_static_secret", "audit_gate"),
    ("env_release.rs", "release_static_secret_env", "audit_gate"),
    ("password_hash.rs", "release_password_hash", "audit_gate"),
    ("scram_verifier.rs", "release_scram_verifier", "audit_gate"),
    (
        "scram_verifier.rs",
        "release_scram_verifier_env",
        "audit_gate",
    ),
    ("app_jwt.rs", "sign_app_jwt", "audit_gate"),
    // A sync export opens values to seal them to the target (ADR 0041).
    ("secret_sync.rs", "sync_export", "audit_gate"),
    // Release manifest signing (ADR 0040): the signer asks before it spends a
    // version and again as it records the signature.
    ("signing_key_ops.rs", "admit", "release_admit"),
    ("signing_key_ops.rs", "accepted", "release_admit"),
    ("signing_key_ops.rs", "release_admit", "audit_gate"),
    // The one place the proxy and database gate reaches the tracker.
    ("proxy_ops.rs", "proxy_gate", "audit_gate"),
    ("proxy_ops.rs", "reauthorize_stream", "proxy_gate"),
];

/// Gated functions that are not `pub fn` of `impl Runtime`.
const INNER: &[&str] = &[
    "bind_prepared",
    "proxy_gate",
    "reauthorize_stream",
    "admit",
    "accepted",
    "release_admit",
];

/// Functions that grant no authority and release no secret, with why.
/// Reasons: `view` reads state, `defense` only narrows authority or ends a
/// grant, `admin` is an administrator's or quorum's act that creates or
/// changes no live grant, `ship` is the shipping path the gate needs to
/// recover, `delegate` ends in a gated call, `store` takes a secret in.
const EXEMPT: &[(&str, &str)] = &[
    ("init_vault", "admin"),
    ("load_signing_keys", "admin"),
    ("signing_key_create", "store"),
    ("signing_key_import", "store"),
    ("signing_key_public", "view"),
    ("signing_key_delete", "defense"),
    ("import_secret", "store"),
    ("import_new_secret", "store"),
    ("retire_secret", "defense"),
    ("retire_static_secret", "defense"),
    ("sync_offer", "view"),
    ("sync_import_begin", "store"),
    ("sync_import_entry", "store"),
    ("sync_commit", "store"),
    ("inspect_secret", "view"),
    ("backup_vault", "admin"),
    ("restore", "admin"),
    ("reauthorize_db_connection", "delegate"),
    ("end_db_connection", "defense"),
    // Names the connections core would cut and counts push channels: it only
    // ends grants (ADR 0013 step 5), and releases no secret.
    ("db_connections_to_cut", "defense"),
    ("db_revoke_subscribe", "defense"),
    ("fence_view", "view"),
    ("fence_submit", "admin"),
    ("admit_incarnation", "admin"),
    ("is_mcp_peer", "view"),
    ("mcp_admit", "delegate"),
    // Refuses what a `--migrate-from-software-kek` store does not serve: it
    // only narrows authority, and releases no secret.
    ("migrate_only_admit", "defense"),
    ("migration_standing", "view"),
    ("migrate_begin", "admin"),
    ("migrate_begin_receipt", "admin"),
    ("migrate_export", "admin"),
    ("migrate_erase", "defense"),
    ("migrate_erase_receipt", "defense"),
    ("migrate_abort", "defense"),
    ("migrate_receive", "admin"),
    ("migrate_receipt", "admin"),
    ("migrate_activate", "admin"),
    ("record_incidents", "defense"),
    ("require_monitor", "view"),
    ("record_gap", "defense"),
    ("acknowledge_cursor", "defense"),
    ("monitor_cursor", "view"),
    ("monitor_gaps", "view"),
    ("incident_report", "view"),
    ("rotation_work", "view"),
    ("frozen_sources", "view"),
    ("clear_incident_blocks", "admin"),
    ("incident_clear_request", "admin"),
    ("clear_incident_blocks_approved", "admin"),
    ("keep_pending_refusals", "defense"),
    // Test builds only (`test-hold-state-lock`): holds the lock, grants nothing.
    ("hold_state_lock", "view"),
    ("complete_mint", "delegate"),
    ("record_inspect", "defense"),
    ("pending_revocations", "view"),
    ("request_revoke", "defense"),
    ("record_revoke", "defense"),
    ("provider_leases_for", "view"),
    ("provider_leases", "view"),
    ("report_source_health", "defense"),
    ("sources_healthy", "view"),
    ("end_proxy_request", "defense"),
    ("audit_pull", "ship"),
    ("submit_receipt", "ship"),
    ("shipper_ack", "ship"),
    ("audit_status", "ship"),
    ("receipt_tick", "ship"),
    ("audit_gate_for", "ship"),
    ("require_recorded", "view"),
    ("ships_audit", "view"),
    ("audit_epochs", "ship"),
    ("audit_history", "ship"),
    ("rotate_audit_key", "admin"),
    ("rotation_start", "defense"),
    ("rotation_advance", "defense"),
    ("rotation_report", "defense"),
    ("rotation_report_candidate", "defense"),
    ("rotation_record_cleanup", "defense"),
    ("rotation_abort", "defense"),
    ("rotation_jobs", "view"),
    ("rotation_job", "view"),
    ("rotation_orders", "view"),
    ("rotation_approval_request", "view"),
    ("rotation_start_approved", "defense"),
    ("rotation_advance_approved", "defense"),
    ("rotation_reconcile", "defense"),
    ("rotation_outstanding", "view"),
    ("scheduled_rotation_tick", "defense"),
    ("rotation_schedules", "view"),
    ("bootstrap", "admin"),
    ("open", "admin"),
    ("state", "view"),
    ("audit_public_key", "view"),
    ("apply_policy", "admin"),
    ("expire_due", "defense"),
    ("session_view", "view"),
    ("emergency_stop", "defense"),
    ("deny", "defense"),
    ("confirm_reconcile", "admin"),
    ("denial_report", "view"),
    ("shutdown_clean", "admin"),
    ("verify_audit", "view"),
    ("journal_fill", "view"),
    ("seal_migrate", "admin"),
    ("seal_migration_request", "view"),
    ("seal_migrate_approved", "admin"),
    ("erase_retired_seal", "defense"),
    ("seal_retire_request", "view"),
    ("erase_retired_seal_approved", "defense"),
    ("store_static_secret", "store"),
    ("approval_request", "view"),
    ("approval_execute", "admin"),
    ("approval_pending", "view"),
    ("roster_for", "view"),
    ("roster", "view"),
];

fn src_dir() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src")
}

fn sources() -> Vec<(String, String)> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(src_dir()).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
            v.push((name, std::fs::read_to_string(&p).unwrap()));
        }
    }
    v.sort();
    v
}

/// The `pub fn` names inside `impl Runtime {` blocks of one file.
fn runtime_fns(text: &str) -> Vec<String> {
    let mut inside = false;
    let mut out = Vec::new();
    for l in text.lines() {
        if l.starts_with("impl Runtime {") {
            inside = true;
        } else if inside && l == "}" {
            inside = false;
        } else if inside {
            if let Some(rest) = l.strip_prefix("    pub fn ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                out.push(name);
            }
        }
    }
    out
}

/// The bodies of every function called `name` in `text`, up to the next
/// function of the same indent or the end of its impl block.
fn bodies(text: &str, name: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        let is_fn = [
            format!("pub fn {name}("),
            format!("fn {name}("),
            format!("pub(super) fn {name}("),
            format!("pub(crate) fn {name}("),
        ]
        .iter()
        .any(|p| t.starts_with(p.as_str()));
        if !is_fn {
            continue;
        }
        let indent = l.len() - t.len();
        let mut body = String::new();
        for next in &lines[i..] {
            body.push_str(next);
            body.push('\n');
            // The closing brace of the function, at its own indent.
            if next.len() >= indent
                && next.trim_start() == "}"
                && next.len() - next.trim_start().len() == indent
            {
                break;
            }
        }
        out.push(body);
    }
    out
}

#[test]
fn every_runtime_operation_is_gated_or_named_exempt() {
    let gated: BTreeSet<&str> = GATED.iter().map(|g| g.1).collect();
    let exempt: BTreeSet<&str> = EXEMPT.iter().map(|e| e.0).collect();
    assert!(
        gated.is_disjoint(&exempt),
        "a function is both gated and exempt"
    );
    let mut found = BTreeSet::new();
    let mut missing = Vec::new();
    for (file, text) in sources() {
        for f in runtime_fns(&text) {
            found.insert(f.clone());
            if !gated.contains(f.as_str()) && !exempt.contains(f.as_str()) {
                missing.push(format!("{file}: {f}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "these `impl Runtime` functions are neither gated nor exempt; put the \
         audit deadline gate in each one that grants authority or releases a \
         secret and list it in GATED, or list it in EXEMPT with the reason it \
         does not: {missing:?}"
    );
    // A table entry for a function that no longer exists hides a removal.
    for g in GATED.iter().map(|g| g.1).chain(exempt.iter().copied()) {
        if INNER.contains(&g) {
            continue;
        }
        assert!(
            found.contains(g),
            "table names {g}, which is not a Runtime fn"
        );
    }
}

#[test]
fn every_gated_operation_reaches_the_gate() {
    let all = sources();
    for (file, name, token) in GATED {
        let text = &all.iter().find(|(f, _)| f == file).unwrap().1;
        let bs = bodies(text, name);
        assert!(!bs.is_empty(), "{file}: no function {name}");
        assert!(
            bs.iter().any(|b| b.contains(token)),
            "{file}: {name} no longer reaches {token}: the audit deadline gate is gone"
        );
    }
}

#[test]
fn both_daemon_signing_paths_are_gated() {
    let daemon = std::fs::read_to_string(src_dir().join("daemon.rs")).unwrap();
    // Every call that signs for a peer must follow a `gate_signing` call.
    let mut signs = 0;
    // A release manifest (format 2) is gated inside the signer instead, listed
    // in [`GATED`].
    for pat in [".sign(peer.uid", "signer.sign_audited("] {
        for (at, _) in daemon.match_indices(pat) {
            signs += 1;
            let before = &daemon[at.saturating_sub(900)..at];
            assert!(
                before.contains("gate_signing"),
                "a signing call in daemon.rs ({pat}) has no audit deadline gate before it"
            );
        }
    }
    assert!(
        signs >= 2,
        "the daemon's signing calls moved: update this test"
    );
}
