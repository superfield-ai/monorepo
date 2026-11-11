//! Integration test: serve a surface to two roles and attempt a privileged action as the lesser one.
//!
//! Required by forgectl feature `melt-ui-chord-validator`:
//! - melt-ui validates Chord specs against runtimeVersion 1
//! - melt-ui serves role-scoped surfaces
//! - An unprivileged action on a surface fails
//!
//! Real executed integration test with zero silent skips.

use melt_ui::{ActionError, Observation, SurfaceClass, UiService, Validator};
use serde_json::{json, Value};

fn sample_spec() -> Value {
    json!({
        "name": "company-inventory",
        "runtimeVersion": "1",
        "entities": [
            {
                "name": "InventoryItem",
                "fields": [
                    { "name": "sku", "type": "id" },
                    { "name": "title", "type": "text" },
                    { "name": "quantity", "type": "number" }
                ]
            }
        ],
        "surfaces": {
            "desktop": {
                "component": "stack",
                "props": { "direction": "column", "gap": "md" },
                "children": [
                    {
                        "component": "heading",
                        "props": { "text": "Inventory Management" }
                    },
                    {
                        "component": "data-table",
                        "bind": "InventoryItem",
                        "props": { "columns": ["sku", "title", "quantity"] }
                    },
                    {
                        "component": "action",
                        "action": "navigate",
                        "props": { "label": "Refresh View" }
                    },
                    {
                        "component": "action",
                        "action": "save",
                        "props": { "label": "Save Item", "variant": "primary" }
                    },
                    {
                        "component": "action",
                        "action": "publish",
                        "props": { "label": "Publish Catalog", "variant": "danger" }
                    }
                ]
            },
            "mobile": {
                "component": "stack",
                "props": { "direction": "column" },
                "children": [
                    {
                        "component": "data-table",
                        "bind": "InventoryItem"
                    },
                    {
                        "component": "action",
                        "action": "save",
                        "props": { "label": "Save Item" }
                    }
                ]
            }
        },
        "actions": [
            { "name": "navigate", "capability": "view.navigate" },
            { "name": "save", "capability": "entity.save", "entity": "InventoryItem" },
            { "name": "publish", "capability": "studio.publish" }
        ],
        "roles": {
            "operator": ["navigate", "save", "publish"],
            "editor": ["navigate", "save"],
            "viewer": ["navigate"]
        }
    })
}

#[test]
fn serve_surface_to_two_roles_and_attempt_privileged_action_as_lesser_one() {
    let spec = sample_spec();

    // 1. Validate spec against runtimeVersion 1
    let validator = Validator::load_embedded().expect("embedded contract validator must load");
    let obs = validator.validate(&spec);
    assert_eq!(
        obs,
        Observation::accept(),
        "spec must pass validation under runtimeVersion 1"
    );

    // 2. Initialize UiService
    let service = UiService::new(spec).expect("UiService must initialize from valid spec");

    // Check roles
    let roles = service.roles();
    assert!(roles.contains(&"operator".to_string()));
    assert!(roles.contains(&"editor".to_string()));
    assert!(roles.contains(&"viewer".to_string()));

    // 3. Serve surface to two roles: "editor" (privileged) and "viewer" (lesser)
    let editor_surface = service
        .serve_surface("editor", SurfaceClass::Desktop)
        .expect("serve desktop surface to editor");
    let viewer_surface = service
        .serve_surface("viewer", SurfaceClass::Desktop)
        .expect("serve desktop surface to viewer");

    // Editor (privileged) surface verification:
    // Editor has save (entity.save) and navigate (view.navigate), but NOT publish (studio.publish).
    assert_eq!(editor_surface.role, "editor");
    let editor_actions: Vec<&str> = editor_surface
        .offered_actions
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert!(editor_actions.contains(&"navigate"));
    assert!(editor_actions.contains(&"save"));
    assert!(!editor_actions.contains(&"publish"));

    let editor_children = editor_surface
        .surface
        .pointer("/children")
        .and_then(Value::as_array)
        .expect("children array on editor surface");

    let editor_action_components: Vec<&str> = editor_children
        .iter()
        .filter(|c| c["component"] == "action")
        .filter_map(|c| c["action"].as_str())
        .collect();
    assert_eq!(
        editor_action_components,
        vec!["navigate", "save"],
        "editor surface must contain navigate and save, but not publish"
    );

    // Viewer (lesser) surface verification:
    // Viewer only has navigate (view.navigate). Both save and publish must be pruned.
    assert_eq!(viewer_surface.role, "viewer");
    let viewer_actions: Vec<&str> = viewer_surface
        .offered_actions
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert_eq!(viewer_actions, vec!["navigate"]);

    let viewer_children = viewer_surface
        .surface
        .pointer("/children")
        .and_then(Value::as_array)
        .expect("children array on viewer surface");

    let viewer_action_components: Vec<&str> = viewer_children
        .iter()
        .filter(|c| c["component"] == "action")
        .filter_map(|c| c["action"].as_str())
        .collect();
    assert_eq!(
        viewer_action_components,
        vec!["navigate"],
        "viewer surface must only offer navigate; save and publish must be pruned"
    );

    // 4. Attempt privileged action "save" (entity.save) as the privileged role ("editor")
    let editor_exec = service
        .execute_action(
            "editor",
            "save",
            Some(&json!({ "title": "Widget A", "quantity": 10 })),
        )
        .expect("privileged role 'editor' must succeed in executing 'save'");
    assert!(editor_exec.applied);
    assert_eq!(editor_exec.capability, "entity.save");
    assert!(editor_exec.privileged);

    // SCOUT(melt-protocol-dead-surface-removal) TEST: the two `lacks capability` reason asserts below come from the
    // capability check in action.rs. They pass after that check is deleted only if the `lacks capability` text moves
    // into the named-grant denial; otherwise the denial reads `is not granted action` and these asserts and
    // chord/frames.md change. Name the choice.
    // 5. Attempt privileged action "save" as the lesser role ("viewer") -> MUST FAIL!
    let viewer_exec_err = service
        .execute_action(
            "viewer",
            "save",
            Some(&json!({ "title": "Malicious edit" })),
        )
        .expect_err("lesser role 'viewer' must fail to execute privileged action 'save'");

    match viewer_exec_err {
        ActionError::Denied {
            role,
            capability,
            reason,
        } => {
            assert_eq!(role, "viewer");
            assert_eq!(capability, "entity.save");
            assert_eq!(
                reason, "role 'viewer' lacks capability 'entity.save'",
                "must match normative Chord error format exactly"
            );
        }
        other => panic!("expected ActionError::Denied, got {other:?}"),
    }

    // 6. Attempt privileged action "publish" (studio.publish) as editor -> MUST ALSO FAIL!
    let editor_publish_err = service
        .execute_action("editor", "publish", None)
        .expect_err("editor does not have studio.publish");
    match editor_publish_err {
        ActionError::Denied {
            role,
            capability,
            reason,
        } => {
            assert_eq!(role, "editor");
            assert_eq!(capability, "studio.publish");
            assert_eq!(reason, "role 'editor' lacks capability 'studio.publish'");
        }
        other => panic!("expected ActionError::Denied, got {other:?}"),
    }

    // 7. Attempt privileged action "publish" as operator -> SUCCEEDS
    let operator_publish = service
        .execute_action("operator", "publish", None)
        .expect("operator must succeed in executing publish");
    assert!(operator_publish.applied);
    assert_eq!(operator_publish.capability, "studio.publish");
    assert!(operator_publish.privileged);

    // 8. Unprivileged action "navigate" succeeds for all roles that have it granted
    let viewer_nav = service
        .execute_action("viewer", "navigate", None)
        .expect("viewer may execute navigate");
    assert!(viewer_nav.applied);
    assert!(!viewer_nav.privileged);

    // 9. Unknown role or unknown action fails safely
    assert!(matches!(
        service.execute_action("intruder", "save", None),
        Err(ActionError::UnknownRole { .. })
    ));
    assert!(matches!(
        service.execute_action("editor", "delete_all", None),
        Err(ActionError::UnknownAction { .. })
    ));
}

#[test]
fn mobile_surface_scoping_also_respects_roles() {
    let spec = sample_spec();
    let service = UiService::new(spec).expect("service initializes");

    let editor_mobile = service
        .serve_surface("editor", SurfaceClass::Mobile)
        .expect("editor mobile surface");
    let viewer_mobile = service
        .serve_surface("viewer", SurfaceClass::Mobile)
        .expect("viewer mobile surface");

    let editor_children = editor_mobile.surface["children"].as_array().unwrap();
    let viewer_children = viewer_mobile.surface["children"].as_array().unwrap();

    assert_eq!(editor_children.len(), 2, "editor gets data-table and save");
    assert_eq!(viewer_children.len(), 1, "viewer only gets data-table");
    assert_eq!(viewer_children[0]["component"], "data-table");
}
