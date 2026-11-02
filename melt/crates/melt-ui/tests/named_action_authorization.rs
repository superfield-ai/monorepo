//! A role must hold the named action, not merely a sibling action with the same capability.
//! Feature `melt-ui-named-action-authorization` (review finding PROD-01).

use melt_ui::{ActionError, UiService};
use serde_json::{json, Value};

fn spec() -> Value {
    json!({
        "name": "named-grants",
        "runtimeVersion": "1",
        "entities": [{ "name": "Doc", "fields": [{ "name": "id", "type": "id" }] }],
        "surfaces": {
            "desktop": { "component": "stack", "props": { "direction": "column", "gap": "md" }, "children": [
                { "component": "action", "action": "edit_self", "props": { "label": "Edit" } }
            ] },
            "mobile": { "component": "stack", "props": { "direction": "column", "gap": "md" }, "children": [
                { "component": "action", "action": "edit_self", "props": { "label": "Edit" } }
            ] }
        },
        "actions": [
            { "name": "edit_self", "capability": "entity.save" },
            { "name": "edit_admin", "capability": "entity.save" },
            { "name": "read", "capability": "view.navigate" }
        ],
        "roles": {
            "self": ["edit_self"],
            "admin": ["edit_self", "edit_admin"],
            "reader": ["read"],
            "nobody": []
        }
    })
}

#[test]
fn named_grant_matrix_over_role_action_capability() {
    let svc = UiService::new(spec()).expect("service");
    // (role, action, expected granted)
    let matrix = [
        ("self", "edit_self", true),
        ("self", "edit_admin", false),
        ("self", "read", false),
        ("admin", "edit_self", true),
        ("admin", "edit_admin", true),
        ("admin", "read", false),
        ("reader", "read", true),
        ("reader", "edit_self", false),
        ("reader", "edit_admin", false),
        ("nobody", "edit_self", false),
        ("nobody", "edit_admin", false),
        ("nobody", "read", false),
    ];
    for (role, action, granted) in matrix {
        let r = svc.execute_action(role, action, None);
        if granted {
            assert!(r.expect("granted action runs").applied, "{role}/{action}");
        } else {
            match r {
                Err(ActionError::Denied { reason, .. }) => {
                    // A sibling-capability refusal must name the action.
                    if action.starts_with("edit_") && role != "reader" && role != "nobody" {
                        assert!(reason.contains(action), "{role}/{action}: {reason}");
                    }
                }
                other => panic!("{role}/{action} must be denied, got {other:?}"),
            }
        }
    }
}

#[test]
fn is_allowed_keeps_capability_semantics() {
    let svc = UiService::new(spec()).expect("service");
    assert!(svc.authority().is_allowed("self", "entity.save"));
    assert!(!svc.authority().is_allowed("reader", "entity.save"));
}
