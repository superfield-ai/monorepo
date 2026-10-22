//! `control-plane-budgets`: the limits this crate enforces, one test per
//! key — the named refusal past the limit and acceptance at it — plus the
//! retention sweep on a fake clock.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::budgets::ControlPlaneBudgets;
use flowd_authority::{Code, DurableConfig, DurableStore};
use forge_flowd_protocol::{EventKind, OperationStatus, SessionConstraints};

fn store(budgets: ControlPlaneBudgets) -> (DurableStore, String) {
    let store =
        DurableStore::new_in_memory("budgets", DurableConfig::with_control_plane(budgets)).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-root").unwrap();
    (store, token.as_str().to_string())
}

fn enroll(store: &DurableStore, admin: &str) -> String {
    let (_, _, token) = store
        .enroll_controller(
            admin,
            "ctl",
            vec!["operation.read".to_string(), "session.delegate".to_string()],
            None,
            SessionConstraints::default(),
            true,
            3600,
            3600,
        )
        .unwrap();
    token.as_str().to_string()
}

fn delegate(store: &DurableStore, parent: &str) -> Result<(u32, String), flowd_authority::Status> {
    store
        .create_child_session(
            parent,
            vec!["operation.read".to_string(), "session.delegate".to_string()],
            None,
            SessionConstraints::default(),
            true,
            3600,
            None,
        )
        .map(|(info, _, token)| (info.depth, token.as_str().to_string()))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// `control_plane.max_delegation_depth`: depth 4 is reachable, depth 5 is
/// refused by key (and by the depth rule, not by `may_delegate`).
#[test]
fn delegation_depth_is_accepted_at_the_limit_and_refused_by_name_past_it() {
    let (store, admin) = store(ControlPlaneBudgets::default());
    let mut token = enroll(&store, &admin); // depth 1
    for expected_depth in 2..=4 {
        let (depth, child) = delegate(&store, &token).unwrap();
        assert_eq!(depth, expected_depth);
        token = child;
    }
    let err = delegate(&store, &token).unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert!(
        err.message()
            .starts_with("control_plane.max_delegation_depth"),
        "{}",
        err.message()
    );

    // A smaller configured depth moves the line with it.
    let (store, admin) = self::store(ControlPlaneBudgets {
        max_delegation_depth: 2,
        ..Default::default()
    });
    let token = enroll(&store, &admin);
    let (_, child) = delegate(&store, &token).unwrap();
    let err = delegate(&store, &child).unwrap_err();
    assert!(err
        .message()
        .contains("control_plane.max_delegation_depth exceeded: 3 levels observed, limit is 2"));
}

/// `control_plane.max_credential_overlap_secs`: 60 s is honoured exactly,
/// 61 s is refused by key rather than silently clamped.
#[test]
fn credential_overlap_is_honoured_at_the_limit_and_refused_by_name_past_it() {
    let (store, admin) = store(ControlPlaneBudgets::default());
    let token = enroll(&store, &admin);
    let before = now();
    let (_, _, new_token, old_expires_at) = store.rotate_credential(&token, 60).unwrap();
    assert!(old_expires_at >= before + 60 && old_expires_at <= now() + 60);

    let err = store.rotate_credential(new_token.as_str(), 61).unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(
        err.message()
            .starts_with("control_plane.max_credential_overlap_secs"),
        "{}",
        err.message()
    );
}

/// `control_plane.max_output_event_bytes`: a payload of exactly the budget
/// is appended; one byte more is refused by key before anything is written.
#[test]
fn output_event_size_is_accepted_at_the_limit_and_refused_by_name_past_it() {
    let (store, admin) = store(ControlPlaneBudgets::default());
    let token = enroll(&store, &admin);
    let (op, _, _) = store
        .admit_operation(
            &token,
            "operation.read",
            None,
            "k1",
            "d1",
            "read",
            "{}",
            false,
        )
        .unwrap();
    let limit = ControlPlaneBudgets::default().max_output_event_bytes as usize;
    // A JSON string serializes as `"` + body + `"`.
    let at_limit = serde_json::Value::String("x".repeat(limit - 2));
    let past_limit = serde_json::Value::String("x".repeat(limit - 1));
    store
        .append_event(&op, EventKind::StateChange, at_limit)
        .unwrap();
    let stored_before = store.get_operation(&op).unwrap().unwrap().events.len();
    let err = store
        .append_event(&op, EventKind::StateChange, past_limit)
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("control_plane.max_output_event_bytes"),
        "{err}"
    );
    let state = store.get_operation(&op).unwrap().unwrap();
    assert_eq!(
        state.events.len(),
        stored_before,
        "the oversized event was not stored"
    );
}

/// `control_plane.result_retention_secs` on a fake clock: nothing goes
/// before the window closes, the completed result (operation, admission
/// record, idempotency entry) goes once it does, a live operation never
/// does, and a reopen does not resurrect what was swept.
#[test]
fn retention_sweep_on_a_fake_clock() {
    let retention = 1_000;
    let dir = tempfile::tempdir().unwrap();
    let config = DurableConfig::with_control_plane(ControlPlaneBudgets {
        result_retention_secs: retention,
        ..Default::default()
    });
    let store = DurableStore::create_or_open(dir.path(), "retention", config.clone()).unwrap();
    assert_eq!(store.config().result_retention_seconds, retention);
    let (_, _, admin) = store.bootstrap_operator("op-root").unwrap();
    let token = enroll(&store, admin.as_str());
    let session_id = store
        .authenticate_and_authorize(&token, "operation.read", None)
        .unwrap()
        .session_id;

    let (done, _, _) = store
        .admit_operation(
            &token,
            "operation.read",
            None,
            "done",
            "d",
            "read",
            "{}",
            false,
        )
        .unwrap();
    let (live, _, _) = store
        .admit_operation(
            &token,
            "operation.read",
            None,
            "live",
            "d",
            "read",
            "{}",
            false,
        )
        .unwrap();
    store
        .transition_operation_status(&done, OperationStatus::Running)
        .unwrap();
    store
        .transition_operation_status(&done, OperationStatus::Succeeded)
        .unwrap();
    let finished = now();

    // Fake clock just inside the window: nothing is removed.
    let report = store
        .sweep_expired_results(finished + retention - 10)
        .unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(store.lookup_request(&session_id, "done").is_ok());

    // Fake clock past the window: only the completed result goes.
    let report = store
        .sweep_expired_results(finished + retention + 1)
        .unwrap();
    assert_eq!(report.removed, vec![done]);
    assert_eq!(report.skipped_live, 0);
    assert!(store.get_operation(&done).unwrap().is_none());
    assert!(store.get_operation(&live).unwrap().is_some());
    assert!(matches!(
        store.lookup_request(&session_id, "done"),
        Err(flowd_authority::DurableError::NotFound(_))
    ));
    assert!(store.lookup_request(&session_id, "live").is_ok());
    assert!(!dir
        .path()
        .join("operations")
        .join(format!("{done}.json"))
        .exists());
    assert!(
        !flowd_authority::durable::admission::admissions_dir(dir.path())
            .join(format!("{done}.json"))
            .exists()
    );

    // Reopen: the swept record stays gone, the live one is rebuilt.
    drop(store);
    let reopened = DurableStore::open(dir.path(), "retention", config).unwrap();
    assert!(reopened.get_operation(&done).unwrap().is_none());
    assert!(reopened.get_operation(&live).unwrap().is_some());
}

/// The one operator key feeds the internal field: no second retention
/// knob can disagree with `control_plane.result_retention_secs`.
#[test]
fn with_control_plane_is_the_single_source_of_retention() {
    let config = DurableConfig::with_control_plane(ControlPlaneBudgets {
        result_retention_secs: 42,
        ..Default::default()
    });
    assert_eq!(config.result_retention_seconds, 42);
    assert_eq!(config.control_plane.result_retention_secs, 42);
    assert_eq!(
        DurableConfig::default().result_retention_seconds,
        ControlPlaneBudgets::default().result_retention_secs
    );
}
