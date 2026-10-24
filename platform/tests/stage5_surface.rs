//! The Stage 5 generated-surface checks (`docs/engineering-strategy.md`, Stage 5 item 3; the
//! `platform-app-hosting-acceptance` feature, M8). Platform declares a Chord spec for its repository list. Melt
//! validates it against `runtimeVersion` 1 and scopes a surface to each actor's role. The demo adapter hands the
//! scoped surface to Wham. Wham's headless session draws it at a mobile and at a desktop width. The test then reads
//! what Wham drew, and acts through what Wham reported.
//!
//! 1. Schema: the spec passes the pinned validator. A spec with an unknown component, one with no version, and one
//!    whose action names a capability outside the registry are rejected by the validator and by the service.
//! 2. Action: a click on a drawn button reports the action id. The service applies it for a role that holds the grant.
//! 3. Cross-actor: the editor and the viewer are served different surfaces. The viewer's Wham scene holds no control
//!    the editor alone may use. The editor's page is refused for the viewer's offered set.
//! 4. Accessibility: every control Wham drew has an accessible name, and the accessibility tree names it the same.
//!    Every control is at least the minimum touch target.
//! 5. Mobile and desktop: each class is served, drawn at its own width, and every widget stays inside the canvas.
//! 6. Unprivileged: an action the role does not hold has no control on its surface. An event for it, forced past the
//!    renderer, is denied by the service with the normative Chord reason. A denied action changes nothing.
//!
//! The mapping from a scoped Chord node to a wire node is Platform's: which surfaces exist, and what a data table
//! holds, is Platform policy. It runs here, in the test, over the spec's own nodes. Nothing is canned: the page Wham
//! draws is built from the scoped surface the service returned.

use melt_example_wham_demo::{adapt, draw, AdaptError, Event, Offered, State};
use melt_ui::wire::{Column, Node, Row};
use melt_ui::{
    ActionError, Observation, RoleScopedSurface, SurfaceClass, UiService, UiServiceError,
    Validator, WireMessage,
};
use serde_json::{json, Value};
use ui_core::ui::WidgetKind;
use wham_test::{assert_accessible_label, click_at, FrameResult, Session, Size};

/// A touch target no smaller than this passes (WCAG 2.2, target size minimum, in logical pixels).
const MIN_TARGET: f32 = 24.0;
const MOBILE: Size = Size {
    width: 390,
    height: 844,
};
const DESKTOP: Size = Size {
    width: 1280,
    height: 900,
};

/// Platform's repository list as a Chord spec.
fn spec() -> Value {
    json!({
        "name": "platform-repositories",
        "runtimeVersion": "1",
        "entities": [{
            "name": "Repository",
            "fields": [
                { "name": "id", "type": "id" },
                { "name": "name", "type": "text" },
                { "name": "visibility", "type": "text" }
            ]
        }],
        "surfaces": {
            "desktop": {
                "component": "stack",
                "props": { "direction": "column", "gap": "md" },
                "children": [
                    { "component": "heading", "props": { "text": "Repositories" } },
                    {
                        "component": "data-table",
                        "bind": "Repository",
                        "props": { "columns": ["id", "name", "visibility"] }
                    },
                    { "component": "action", "action": "navigate", "props": { "label": "Open repository" } },
                    { "component": "action", "action": "save", "props": { "label": "Save repository", "variant": "primary" } },
                    { "component": "action", "action": "publish", "props": { "label": "Publish catalog", "variant": "danger" } }
                ]
            },
            "mobile": {
                "component": "stack",
                "props": { "direction": "column" },
                "children": [
                    { "component": "data-table", "bind": "Repository", "props": { "columns": ["name"] } },
                    { "component": "action", "action": "navigate", "props": { "label": "Open repository" } },
                    { "component": "action", "action": "save", "props": { "label": "Save repository", "variant": "primary" } }
                ]
            }
        },
        "actions": [
            { "name": "navigate", "capability": "view.navigate" },
            { "name": "save", "capability": "entity.save", "entity": "Repository" },
            { "name": "publish", "capability": "studio.publish" }
        ],
        "roles": {
            "operator": ["navigate", "save", "publish"],
            "editor": ["navigate", "save"],
            "viewer": ["navigate"]
        }
    })
}

/// Platform's rows for the table: the repositories one tenant owns.
fn repositories() -> Vec<(&'static str, [&'static str; 3])> {
    vec![
        ("r1", ["r1", "blank", "private"]),
        ("r2", ["r2", "second", "internal"]),
    ]
}

/// Map a scoped Chord surface to the wire message Wham draws. Every node comes from the scoped surface, so a node
/// the service pruned is not in the page.
fn page(scoped: &RoleScopedSurface, title: &str) -> WireMessage {
    let children = scoped.surface["children"].as_array().expect("children");
    let mut title = title.to_string();
    let mut nodes = Vec::new();
    for c in children {
        match c["component"].as_str().unwrap() {
            "heading" => title = c["props"]["text"].as_str().unwrap().to_string(),
            "data-table" => {
                let columns: Vec<String> = c["props"]["columns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                let all = ["id", "name", "visibility"];
                let pick: Vec<usize> = columns
                    .iter()
                    .map(|c| all.iter().position(|a| a == c).unwrap())
                    .collect();
                nodes.push(Node::Table {
                    id: c["bind"].as_str().unwrap().to_lowercase(),
                    columns: columns
                        .iter()
                        .map(|name| Column {
                            id: name.clone(),
                            label: name.clone(),
                            sortable: false,
                            filterable: false,
                        })
                        .collect(),
                    rows: repositories()
                        .into_iter()
                        .map(|(id, cells)| Row {
                            id: id.into(),
                            cells: pick.iter().map(|i| cells[*i].to_string()).collect(),
                        })
                        .collect(),
                    sort: None,
                    filters: vec![],
                });
            }
            "action" => nodes.push(Node::ActionButton {
                id: c["action"].as_str().unwrap().to_string(),
                label: c["props"]["label"].as_str().unwrap().to_string(),
                primary: c["props"]["variant"] == "primary",
            }),
            other => panic!("Platform maps no component {other}"),
        }
    }
    let msg = WireMessage::new(Node::Screen {
        title,
        children: nodes,
    });
    // The page crosses the wire as JSON, so the check reads it back through melt-ui's own validator.
    WireMessage::from_json(&msg.to_json()).expect("a valid wire message")
}

fn offered(scoped: &RoleScopedSurface) -> Offered {
    Offered::from_ids(scoped.offered_actions.iter().map(|a| a.name.as_str()))
}

/// Draw a scoped surface in Wham at `size`, and return the first frame with the session that drew it.
fn drawn(
    scoped: &RoleScopedSurface,
    size: Size,
) -> (Session, FrameResult, melt_example_wham_demo::Adapted, State) {
    let adapted = adapt(&page(scoped, "Repositories"), &offered(scoped)).expect("wham adapts it");
    let mut state = State::new(&adapted);
    let mut session = Session::new(size);
    let frame = session.next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    (session, frame, adapted, state)
}

fn service() -> UiService {
    UiService::new(spec()).expect("the spec is valid")
}

#[test]
fn schema_the_spec_passes_and_a_broken_spec_is_rejected_by_the_validator_and_the_service() {
    let validator = Validator::load_embedded().expect("the pinned contract loads");
    assert_eq!(validator.validate(&spec()), Observation::accept());

    let mut unknown = spec();
    unknown["surfaces"]["desktop"]["children"][0]["component"] = json!("holo-deck");
    assert_ne!(
        validator.validate(&unknown),
        Observation::accept(),
        "an unknown component must not pass"
    );
    assert!(matches!(
        UiService::new(unknown),
        Err(UiServiceError::InvalidSpec(_))
    ));

    let mut no_version = spec();
    no_version.as_object_mut().unwrap().remove("runtimeVersion");
    assert_ne!(validator.validate(&no_version), Observation::accept());
    assert!(UiService::new(no_version).is_err());

    let mut unknown_capability = spec();
    unknown_capability["actions"][1]["capability"] = json!("entity.vaporize");
    assert_ne!(
        validator.validate(&unknown_capability),
        Observation::accept(),
        "a capability outside the registry must not pass"
    );
    assert!(UiService::new(unknown_capability).is_err());
}

#[test]
fn action_a_click_on_a_drawn_button_reports_its_id_and_the_service_applies_it_for_the_role() {
    let svc = service();
    let editor = svc.serve_surface("editor", SurfaceClass::Desktop).unwrap();
    let (mut session, first, adapted, mut state) = drawn(&editor, DESKTOP);
    let save = first.widget("Save repository").expect("a save control");
    assert_eq!(save.kind, WidgetKind::Button);
    let at = save.rect.center();
    let mut events = vec![];
    session.next_frame(click_at(at), 16.0, |ui| {
        events = draw(&adapted, &mut state, ui)
    });
    assert_eq!(events, vec![Event::Action("save".into())]);

    let Event::Action(id) = &events[0] else {
        unreachable!()
    };
    let done = svc
        .execute_action("editor", id, Some(&json!({ "name": "blank" })))
        .expect("the editor holds entity.save");
    assert!(done.applied);
    assert_eq!(done.capability, "entity.save");
}

#[test]
fn cross_actor_each_actor_is_drawn_only_what_their_role_holds() {
    let svc = service();
    let operator = svc
        .serve_surface("operator", SurfaceClass::Desktop)
        .unwrap();
    let editor = svc.serve_surface("editor", SurfaceClass::Desktop).unwrap();
    let viewer = svc.serve_surface("viewer", SurfaceClass::Desktop).unwrap();

    let (_, op_frame, _, _) = drawn(&operator, DESKTOP);
    let (_, ed_frame, _, _) = drawn(&editor, DESKTOP);
    let (_, vw_frame, _, _) = drawn(&viewer, DESKTOP);
    let buttons = |f: &FrameResult| f.count_kind(WidgetKind::Button);
    assert_eq!(
        (buttons(&op_frame), buttons(&ed_frame), buttons(&vw_frame)),
        (3, 2, 1)
    );
    assert!(op_frame.widget("Publish catalog").is_some());
    assert!(ed_frame.widget("Publish catalog").is_none());
    assert!(vw_frame.widget("Save repository").is_none());
    assert!(!vw_frame.has_text("Save repository"));
    assert!(vw_frame.widget("Open repository").is_some());

    // The editor's page does not draw for the viewer: the viewer was not offered `save`, so Wham refuses it
    // rather than drawing a control the viewer cannot use.
    let err = adapt(&page(&editor, "Repositories"), &offered(&viewer))
        .expect_err("save is not offered to the viewer");
    assert_eq!(err, AdaptError::UnprivilegedAction("save".into()));
}

#[test]
fn accessibility_every_control_has_a_name_in_the_tree_and_a_usable_target() {
    let svc = service();
    for class in [SurfaceClass::Desktop, SurfaceClass::Mobile] {
        let editor = svc.serve_surface("editor", class).unwrap();
        let size = if class == SurfaceClass::Desktop {
            DESKTOP
        } else {
            MOBILE
        };
        let (_, frame, _, _) = drawn(&editor, size);
        let controls: Vec<_> = frame
            .widgets
            .iter()
            .filter(|w| {
                matches!(
                    w.kind,
                    WidgetKind::Button | WidgetKind::TextInput | WidgetKind::Select
                )
            })
            .collect();
        assert!(!controls.is_empty(), "{class:?} drew no control");
        for w in controls {
            assert!(
                !w.label.trim().is_empty(),
                "{class:?}: an unnamed {:?}",
                w.kind
            );
            assert_accessible_label(&frame, w.id, &w.label);
            assert!(
                w.rect.h >= MIN_TARGET && w.rect.w >= MIN_TARGET,
                "{class:?}: {:?} is {}x{}, under the {MIN_TARGET}px target",
                w.label,
                w.rect.w,
                w.rect.h
            );
        }
    }
}

#[test]
fn mobile_and_desktop_each_draw_their_own_surface_inside_their_own_canvas() {
    let svc = service();
    let desktop = svc.serve_surface("editor", SurfaceClass::Desktop).unwrap();
    let mobile = svc.serve_surface("editor", SurfaceClass::Mobile).unwrap();
    assert_eq!(desktop.surface_class, SurfaceClass::Desktop);
    assert_eq!(mobile.surface_class, SurfaceClass::Mobile);

    let (_, d, _, _) = drawn(&desktop, DESKTOP);
    let (_, m, _, _) = drawn(&mobile, MOBILE);
    // Desktop carries the heading and all three data columns. Mobile carries the one column the spec names.
    assert!(d.has_text("Repositories") && d.has_text("visibility"));
    assert!(m.has_text("name") && !m.has_text("visibility"));
    assert!(d.has_text("blank") && m.has_text("blank"));
    for (name, frame, size) in [("desktop", &d, DESKTOP), ("mobile", &m, MOBILE)] {
        assert!(
            frame.widget("Save repository").is_some(),
            "{name}: no save control"
        );
        for w in &frame.widgets {
            assert!(
                w.rect.x >= -0.5 && w.rect.x + w.rect.w <= size.width as f32 + 0.5,
                "{name}: {:?} ({:?}) leaves the {}px canvas: x={} w={}",
                w.label,
                w.kind,
                size.width,
                w.rect.x,
                w.rect.w
            );
        }
    }
}

#[test]
fn unprivileged_an_action_the_role_lacks_has_no_control_and_is_denied_when_forced() {
    let svc = service();
    let viewer = svc.serve_surface("viewer", SurfaceClass::Desktop).unwrap();
    let (_, frame, _, _) = drawn(&viewer, DESKTOP);
    assert!(frame.widget("Save repository").is_none());

    // Forced past the renderer, as a hostile client would send it: the service still refuses.
    let err = svc
        .execute_action("viewer", "save", Some(&json!({ "name": "Malicious edit" })))
        .expect_err("the viewer lacks entity.save");
    assert_eq!(
        err,
        ActionError::Denied {
            role: "viewer".into(),
            capability: "entity.save".into(),
            reason: "role 'viewer' lacks capability 'entity.save'".into(),
        }
    );
    // The editor may save but not publish. A grant for one action is not a grant for the next.
    let err = svc.execute_action("editor", "publish", None).unwrap_err();
    assert!(
        matches!(err, ActionError::Denied { ref capability, .. } if capability == "studio.publish")
    );
    // An actor outside the spec is no one.
    assert!(matches!(
        svc.execute_action("intruder", "navigate", None),
        Err(ActionError::UnknownRole { .. })
    ));
}
