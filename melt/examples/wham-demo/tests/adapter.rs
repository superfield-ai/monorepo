//! Headless proof: the wire message is adapted to wham's models and wham's headless session draws
//! the labels, values and actions the message names. No browser, so it runs in CI.

use melt_example_wham_demo::{
    adapt, draw, AdaptError, Demo, Event, Offered, Rendered, State, View,
};
use melt_ui::wire::{Column, Entry, Field, FieldKind, ListItem, Node, Row, Tone};
use melt_ui::WireMessage;
use ui_core::ui::WidgetKind;
use wham_test::{click_at, Session, Size};

fn page() -> WireMessage {
    WireMessage::new(Node::Screen {
        title: "Record PO-1042".into(),
        children: vec![
            Node::Banner {
                tone: Tone::Warning,
                text: "Awaiting approval".into(),
            },
            Node::KeyValue {
                entries: vec![Entry {
                    label: "Supplier".into(),
                    value: "Acme Tooling".into(),
                }],
            },
            Node::List {
                items: vec![
                    ListItem {
                        id: "i1".into(),
                        text: "Check the invoice".into(),
                    },
                    ListItem {
                        id: "i2".into(),
                        text: "Confirm the delivery".into(),
                    },
                ],
            },
            Node::Table {
                id: "lines".into(),
                columns: vec![Column {
                    id: "sku".into(),
                    label: "Part".into(),
                    sortable: true,
                    filterable: false,
                }],
                rows: vec![Row {
                    id: "r1".into(),
                    cells: vec!["Bracket-77".into()],
                }],
                sort: None,
                filters: vec![],
            },
            Node::Form {
                id: "approve".into(),
                fields: vec![
                    Field {
                        id: "note".into(),
                        label: "Approval note".into(),
                        kind: FieldKind::Text,
                        required: true,
                        value: "Looks fine".into(),
                    },
                    Field {
                        id: "due".into(),
                        label: "Due date".into(),
                        kind: FieldKind::Date,
                        required: false,
                        value: "2026-11-02".into(),
                    },
                    Field {
                        id: "team".into(),
                        label: "Team".into(),
                        kind: FieldKind::Select {
                            options: vec!["Ops".into(), "Finance".into()],
                        },
                        required: false,
                        value: "Finance".into(),
                    },
                ],
                submit_label: "Approve order".into(),
            },
            Node::ActionButton {
                id: "reject".into(),
                label: "Reject order".into(),
                primary: false,
            },
            Node::ActionButton {
                id: "purge".into(),
                label: "Purge record".into(),
                primary: false,
            },
        ],
    })
}

/// The wire message as the server sends it, read back through the validator.
fn wire(msg: &WireMessage) -> WireMessage {
    WireMessage::from_json(&msg.to_json()).expect("a valid wire message")
}

fn offered() -> Offered {
    Offered::from_ids(["approve", "reject"])
}

/// The page without the unprivileged action: what the server sends a viewer who may only approve and reject.
fn pruned() -> WireMessage {
    let mut m = page();
    if let Node::Screen { children, .. } = &mut m.root {
        children.pop();
    }
    wire(&m)
}

fn session() -> Session {
    Session::new(Size {
        width: 900,
        height: 2400,
    })
}

#[test]
fn scene_has_the_labels_values_and_actions_the_message_names() {
    let adapted = adapt(&pruned(), &offered()).expect("adapts");
    let mut state = State::new(&adapted);
    let frame = session().next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    for text in [
        "Record PO-1042",
        "Awaiting approval",
        "Supplier",
        "Acme Tooling",
        "Check the invoice",
        "Confirm the delivery",
        "Part",
        "Bracket-77",
        "Looks fine",
        "2026-11-02",
        "Finance",
        "Approve order",
        "Reject order",
    ] {
        assert!(frame.has_text(text), "wham scene lacks {text:?}");
    }
    // An input names itself in the accessibility tree and draws its value.
    for (kind, label) in [
        (WidgetKind::TextInput, "Approval note"),
        (WidgetKind::TextInput, "Due date (YYYY-MM-DD)"),
        (WidgetKind::Select, "Team"),
    ] {
        let w = frame
            .widget(label)
            .unwrap_or_else(|| panic!("no widget {label:?}"));
        assert_eq!(w.kind, kind, "{label}");
    }
    assert!(frame.widget("Approve order").is_some());
    assert!(frame.widget("Reject order").is_some());
    for label in ["Approve order", "Reject order"] {
        assert_eq!(
            frame.widget(label).unwrap().kind,
            WidgetKind::Button,
            "{label}"
        );
    }
    assert!(frame.widget("Purge record").is_none());
    assert!(!frame.has_text("Purge record"));
}

#[test]
fn unprivileged_action_is_refused_not_drawn_as_a_control() {
    let err = adapt(&wire(&page()), &offered()).expect_err("purge is not offered");
    assert_eq!(err, AdaptError::UnprivilegedAction("purge".into()));
}

#[test]
fn unprivileged_form_is_refused() {
    let err = adapt(&pruned(), &Offered::from_ids(["reject"])).expect_err("approve is not offered");
    assert_eq!(err, AdaptError::UnprivilegedAction("approve".into()));
}

#[test]
fn nested_screen_is_refused() {
    let inner = Node::Screen {
        title: "Inner".into(),
        children: vec![],
    };
    let m = WireMessage::new(Node::Screen {
        title: "Outer".into(),
        children: vec![inner],
    });
    assert_eq!(adapt(&m, &offered()).unwrap_err(), AdaptError::NestedScreen);
}

#[test]
fn offered_action_click_reports_its_id_only() {
    let adapted = adapt(&pruned(), &offered()).unwrap();
    let mut state = State::new(&adapted);
    let mut s = session();
    let first = s.next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    let at = first.widget("Reject order").unwrap().rect.center();
    let mut events = vec![];
    s.next_frame(click_at(at), 16.0, |ui| {
        events = draw(&adapted, &mut state, ui)
    });
    assert_eq!(events, vec![Event::Action("reject".into())]);
}

#[test]
fn submit_reports_form_values_and_blocks_an_empty_required_field() {
    let adapted = adapt(&pruned(), &offered()).unwrap();
    let mut state = State::new(&adapted);
    let mut s = session();
    let first = s.next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    let at = first.widget("Approve order").unwrap().rect.center();
    let mut events = vec![];
    s.next_frame(click_at(at), 16.0, |ui| {
        events = draw(&adapted, &mut state, ui)
    });
    assert_eq!(
        events,
        vec![Event::Submit {
            form: "approve".into(),
            values: vec![
                ("note".into(), "Looks fine".into()),
                ("due".into(), "2026-11-02".into()),
                ("team".into(), "Finance".into()),
            ],
        }]
    );

    // The same form with an empty required note is not submitted.
    let mut empty = pruned();
    if let Node::Screen { children, .. } = &mut empty.root {
        for c in children {
            if let Node::Form { fields, .. } = c {
                fields[0].value.clear();
            }
        }
    }
    let adapted = adapt(&empty, &offered()).unwrap();
    let mut state = State::new(&adapted);
    let mut s = session();
    let first = s.next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    let at = first.widget("Approve order").unwrap().rect.center();
    let mut events = vec![];
    s.next_frame(click_at(at), 16.0, |ui| {
        events = draw(&adapted, &mut state, ui)
    });
    assert!(events.is_empty(), "a required field is empty: {events:?}");
}

#[test]
fn one_message_renders_in_html_and_in_wham_with_a_toggle() {
    let mut demo = Demo::new(pruned(), offered());
    assert_eq!(demo.view(), View::Html);
    let Rendered::Html(html) = demo.render().unwrap() else {
        panic!("html first")
    };
    assert_eq!(demo.toggle(), View::Wham);
    let Rendered::Wham(adapted) = demo.render().unwrap() else {
        panic!("wham second")
    };
    let mut state = State::new(&adapted);
    let frame = session().next_frame(vec![], 0.0, |ui| {
        draw(&adapted, &mut state, ui);
    });
    for text in [
        "Record PO-1042",
        "Acme Tooling",
        "Bracket-77",
        "Approve order",
        "Reject order",
    ] {
        assert!(html.contains(text), "html lacks {text:?}");
        assert!(frame.has_text(text), "wham lacks {text:?}");
    }
    assert_eq!(demo.toggle(), View::Html);
}

#[test]
fn toggle_to_wham_refuses_the_page_the_html_view_still_renders() {
    let mut demo = Demo::new(wire(&page()), offered());
    assert!(matches!(demo.render(), Ok(Rendered::Html(_))));
    demo.toggle();
    assert!(demo.render().is_err());
}
