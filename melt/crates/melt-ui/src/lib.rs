//! Serves web pages and server-driven UI. Defines the UI model and wire format.
//!
//! Validates Chord domain specs against the pinned runtimeVersion 1 contract,
//! serves role-scoped surfaces, and enforces action authority.
//!
//! Canonical documents:
//! - `docs/engineering-strategy.md` section 3 ("Buy versus build") and section 5 Stage 5 item 3
//! - `chord/README.md`
//! - `chord/conformance/VECTOR-FORMAT.md`
//! - `melt/docs/decisions.md`

pub mod action;
#[cfg(feature = "serve")]
pub mod assets;
pub mod authority;
pub mod html;
pub mod pin;
pub mod service;
pub mod surface;
pub mod validator;
pub mod wire;

pub use action::{execute_action, ActionError, ActionResult};
#[cfg(feature = "serve")]
pub use assets::Assets;
pub use authority::{ActionDef, Authority, AuthorityError};
pub use html::render_html;
pub use pin::{
    sha256_hex, verify_contract_pin, verify_embedded_pin, ContractPin, PinError,
    PINNED_RUNTIME_VERSION, PIN_FILE,
};
pub use service::{UiService, UiServiceError};
pub use surface::{scope_surface, RoleScopedSurface, SurfaceClass, SurfaceError};
pub use validator::{
    capability_registry, component_registry, privileged_capabilities, validate_spec,
    DiagnosticKind, Observation, Validator, Verdict,
};
pub use wire::{
    validate_primary_action, Column, Entry, Field, FieldKind, Filter, ListItem, Node,
    PrimaryActionError, Row, Sort, SortDir, StatusTone, Tone, WireError, WireMessage, WIRE_VERSION,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn valid_spec() -> serde_json::Value {
        serde_json::json!({
            "name": "collab-editor",
            "runtimeVersion": "1",
            "entities": [
                {
                    "name": "Document",
                    "fields": [
                        { "name": "id", "type": "id" },
                        { "name": "title", "type": "text" },
                        { "name": "body", "type": "markdown" }
                    ]
                }
            ],
            "surfaces": {
                "desktop": {
                    "component": "stack",
                    "props": { "direction": "column" },
                    "children": [
                        { "component": "text", "props": { "text": "Welcome" } },
                        {
                            "component": "action",
                            "action": "save",
                            "props": { "label": "Save", "variant": "primary" }
                        }
                    ]
                }
            },
            "actions": [
                { "name": "save", "capability": "entity.save", "entity": "Document" },
                { "name": "navigate", "capability": "view.navigate" }
            ],
            "roles": {
                "editor": ["save", "navigate"],
                "viewer": ["navigate"]
            }
        })
    }

    #[test]
    fn embedded_contract_pin_matches() {
        let pin = verify_embedded_pin().expect("embedded pin must verify");
        assert_eq!(pin.runtime_version, "1");
        assert_eq!(pin.registry_version, "1");
    }

    #[test]
    fn validator_accepts_valid_spec() {
        let validator = Validator::load_embedded().expect("load embedded validator");
        let spec = valid_spec();
        let obs = validator.validate(&spec);
        assert_eq!(obs.verdict, Verdict::Accept);
        assert!(obs.diagnostic_kinds.is_empty());
    }

    #[test]
    fn validator_carve_out_on_missing_runtime_version() {
        let validator = Validator::load_embedded().expect("load embedded validator");
        let mut spec = valid_spec();
        spec.as_object_mut().unwrap().remove("runtimeVersion");

        let obs = validator.validate(&spec);
        assert_eq!(obs.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> = [DiagnosticKind::Schema].into_iter().collect();
        assert_eq!(obs.diagnostic_kinds, expected);
    }

    #[test]
    fn validator_rejects_wrong_runtime_version() {
        let validator = Validator::load_embedded().expect("load embedded validator");
        let mut spec = valid_spec();
        spec["runtimeVersion"] = serde_json::json!("2");

        let obs = validator.validate(&spec);
        assert_eq!(obs.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::VersionSkew]
                .into_iter()
                .collect();
        assert_eq!(obs.diagnostic_kinds, expected);
    }

    #[test]
    fn service_serves_role_scoped_surface_and_enforces_authority() {
        let spec = valid_spec();
        let service = UiService::new(spec).expect("service initializes from valid spec");

        // Serve to editor (privileged)
        let editor_surface = service
            .serve_surface("editor", SurfaceClass::Desktop)
            .expect("serve editor surface");
        assert_eq!(editor_surface.role, "editor");
        assert_eq!(editor_surface.offered_actions.len(), 2);

        // Serve to viewer (lesser role)
        let viewer_surface = service
            .serve_surface("viewer", SurfaceClass::Desktop)
            .expect("serve viewer surface");
        assert_eq!(viewer_surface.role, "viewer");
        assert_eq!(viewer_surface.offered_actions.len(), 1);
        assert_eq!(viewer_surface.offered_actions[0].name, "navigate");

        // Verify the action component "save" was pruned from viewer surface
        let viewer_children = viewer_surface
            .surface
            .pointer("/children")
            .and_then(serde_json::Value::as_array)
            .expect("children array");
        assert_eq!(
            viewer_children.len(),
            1,
            "unprivileged save action should be pruned"
        );
        assert_eq!(viewer_children[0]["component"], "text");

        // Privileged action execution by editor succeeds
        let editor_res = service
            .execute_action("editor", "save", None)
            .expect("editor may execute save");
        assert!(editor_res.applied);
        assert_eq!(editor_res.capability, "entity.save");
        assert!(editor_res.privileged);

        // SCOUT(melt-protocol-dead-surface-removal) TEST: this asserts the `lacks capability` reason the capability
        // check in action.rs produces. The viewer holds no action with capability `entity.save`, so deleting that
        // check alone makes the named-grant check answer `role 'viewer' is not granted action 'save'` and this fails.
        // Either move the `lacks capability` text into the named-grant denial, or change this test and chord/frames.md.
        // Privileged action execution by viewer fails with normative Chord reason
        let viewer_err = service
            .execute_action("viewer", "save", None)
            .expect_err("viewer must not execute save");
        match viewer_err {
            ActionError::Denied {
                role,
                capability,
                reason,
            } => {
                assert_eq!(role, "viewer");
                assert_eq!(capability, "entity.save");
                assert_eq!(reason, "role 'viewer' lacks capability 'entity.save'");
            }
            other => panic!("expected Denied, got {other:?}"),
        }
    }
}
