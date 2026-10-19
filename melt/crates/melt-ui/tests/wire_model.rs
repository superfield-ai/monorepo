//! Wire model proof: every node kind round-trips, and the PO-1042-1 cockpit screens use these nodes only.

use melt_ui::{
    validate_primary_action, Column, Entry, Field, FieldKind, Filter, Node, PrimaryActionError,
    Sort, SortDir, StatusTone, Tone, WireError, WireMessage, WIRE_VERSION,
};

fn s(x: &str) -> String {
    x.to_string()
}

fn col(id: &str, label: &str) -> Column {
    Column {
        id: s(id),
        label: s(label),
        sortable: true,
        filterable: true,
    }
}

/// The filtered queue: family and owner filters, overdue delivery first.
fn queue() -> Node {
    Node::Screen {
        title: s("Exception queue"),
        children: vec![
            Node::Banner {
                tone: Tone::Warning,
                text: s("1 overdue case is unowned"),
            },
            Node::Table {
                id: s("queue"),
                columns: vec![
                    col("ref", "Source reference"),
                    col("family", "Family"),
                    col("owner", "Owner"),
                    col("status", "Status"),
                    col("reason", "Priority reason"),
                ],
                rows: vec![vec![
                    s("PO-1042-1"),
                    s("quantity discrepancy"),
                    s("unowned"),
                    s("Open"),
                    s("Overdue delivery commitment: 40 motors, due 9 October"),
                ]],
                sort: Some(Sort {
                    column: s("reason"),
                    dir: SortDir::Asc,
                }),
                filters: vec![
                    Filter {
                        column: s("family"),
                        value: s("quantity discrepancy"),
                    },
                    Filter {
                        column: s("owner"),
                        value: s("unowned"),
                    },
                ],
            },
        ],
    }
}

/// The PO-1042-1 case detail with its history and the actions an operator takes.
fn case_detail() -> Node {
    Node::Screen {
        title: s("PO-1042-1 quantity discrepancy"),
        children: vec![
            Node::Section {
                title: s("Evidence"),
                children: vec![
                    Node::KeyValue {
                        entries: vec![
                            Entry {
                                label: s("Approved quantity"),
                                value: s("100"),
                            },
                            Entry {
                                label: s("Accepted receipts"),
                                value: s("60 on 7 October"),
                            },
                            Entry {
                                label: s("Outstanding"),
                                value: s("40"),
                            },
                        ],
                    },
                    Node::List {
                        items: vec![s("Receipt R-7 (60 units)")],
                    },
                ],
            },
            Node::Section {
                title: s("History"),
                children: vec![Node::TimelineEntry {
                    at: s("2026-10-13"),
                    actor: s("system"),
                    title: s("Case opened"),
                    detail: s("Overdue by 4 days"),
                }],
            },
            Node::Section {
                title: s("Respond"),
                children: vec![
                    Node::Form {
                        id: s("assign"),
                        fields: vec![Field {
                            id: s("owner"),
                            label: s("Owner"),
                            kind: FieldKind::Text,
                            required: true,
                            value: String::new(),
                        }],
                        submit_label: s("Assign"),
                    },
                    Node::FileInput {
                        id: s("evidence"),
                        label: s("Supplier delivery evidence"),
                        accept: vec![s("text/csv"), s("application/pdf")],
                    },
                    Node::Form {
                        id: s("review"),
                        fields: vec![
                            Field {
                                id: s("role"),
                                label: s("Simulated role"),
                                kind: FieldKind::Select {
                                    options: vec![s("buyer"), s("approver")],
                                },
                                required: true,
                                value: s("buyer"),
                            },
                            Field {
                                id: s("as_of"),
                                label: s("Evaluation date"),
                                kind: FieldKind::Date,
                                required: false,
                                value: s("2026-10-13"),
                            },
                        ],
                        submit_label: s("Evaluate"),
                    },
                    Node::Tabs {
                        id: s("policy"),
                        tabs: vec![s("Rules"), s("History")],
                        selected: 1,
                    },
                    Node::Status {
                        tone: StatusTone::Success,
                        text: s("Open"),
                    },
                    Node::ActionButton {
                        id: s("resolve"),
                        label: s("Resolve"),
                        primary: true,
                    },
                ],
            },
        ],
    }
}

/// Lists the kind name of every node in a tree.
fn kinds(n: &Node, out: &mut Vec<String>) {
    let v = serde_json::to_value(n).unwrap();
    out.push(v["kind"].as_str().unwrap().to_string());
    if let Node::Screen { children, .. } | Node::Section { children, .. } = n {
        children.iter().for_each(|c| kinds(c, out));
    }
}

#[test]
fn every_node_kind_round_trips() {
    let mut seen = Vec::new();
    for root in [queue(), case_detail()] {
        kinds(&root, &mut seen);
        let json = WireMessage::new(root.clone()).to_json();
        assert_eq!(WireMessage::from_json(&json).unwrap().root, root);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen,
        [
            "action_button",
            "banner",
            "file_input",
            "form",
            "key_value",
            "list",
            "screen",
            "section",
            "status",
            "table",
            "tabs",
            "timeline_entry"
        ]
    );
}

#[test]
fn queue_and_detail_carry_the_cockpit_facts() {
    let json = WireMessage::new(queue()).to_json();
    assert!(json.contains("PO-1042-1") && json.contains("\"column\":\"owner\""));
    assert!(WireMessage::new(case_detail())
        .to_json()
        .contains("\"Outstanding\""));
}

#[test]
fn readers_refuse_other_versions_and_unknown_kinds() {
    let bad_version = format!(
        "{{\"version\":{},\"root\":{{\"kind\":\"list\",\"items\":[]}}}}",
        WIRE_VERSION + 1
    );
    assert_eq!(
        WireMessage::from_json(&bad_version),
        Err(WireError::UnsupportedVersion(WIRE_VERSION + 1))
    );
    let unknown = "{\"version\":1,\"root\":{\"kind\":\"carousel\"}}";
    assert!(matches!(
        WireMessage::from_json(unknown),
        Err(WireError::Malformed(_))
    ));
}

#[test]
fn readers_refuse_unknown_fields() {
    let extra_field = "{\"version\":1,\"root\":{\"kind\":\"banner\",\"tone\":\"info\",\"text\":\"hi\",\"extra\":true}}";
    assert!(matches!(
        WireMessage::from_json(extra_field),
        Err(WireError::Malformed(_))
    ));
}

fn button(id: &str, primary: bool) -> Node {
    Node::ActionButton {
        id: s(id),
        label: s(id),
        primary,
    }
}

fn screen(children: Vec<Node>) -> Node {
    Node::Screen {
        title: s("t"),
        children,
    }
}

#[test]
fn primary_flag_round_trips_and_defaults_false() {
    let root = screen(vec![button("a", true), button("b", false)]);
    let json = WireMessage::new(root.clone()).to_json();
    assert_eq!(json.matches("\"primary\":true").count(), 1);
    assert!(!json.contains("\"primary\":false"));
    assert_eq!(WireMessage::from_json(&json).unwrap().root, root);
    let bare = "{\"version\":1,\"root\":{\"kind\":\"action_button\",\"id\":\"x\",\"label\":\"X\"}}";
    assert_eq!(
        WireMessage::from_json(bare).unwrap().root,
        Node::ActionButton {
            id: s("x"),
            label: s("X"),
            primary: false
        }
    );
}

#[test]
fn exactly_one_primary_action_per_view() {
    assert_eq!(validate_primary_action(&case_detail()), Ok(()));
    assert_eq!(
        validate_primary_action(&screen(vec![button("a", false)])),
        Err(PrimaryActionError::None)
    );
    let two = screen(vec![
        button("a", true),
        Node::Section {
            title: s("s"),
            children: vec![button("b", true)],
        },
    ]);
    assert_eq!(
        validate_primary_action(&two),
        Err(PrimaryActionError::Many(vec![s("a"), s("b")]))
    );
}

fn refused(root: &str) {
    let text = format!("{{\"version\":1,\"root\":{root}}}");
    assert!(
        matches!(WireMessage::from_json(&text), Err(WireError::Malformed(_))),
        "accepted: {root}"
    );
}

#[test]
fn malformed_new_shapes_are_refused() {
    let form = |field: &str| {
        format!("{{\"kind\":\"form\",\"id\":\"f\",\"submit_label\":\"Go\",\"fields\":[{field}]}}")
    };
    refused(&form(
        "{\"id\":\"a\",\"label\":\"A\",\"kind\":{\"type\":\"colour\"}}",
    ));
    refused(&form(
        "{\"id\":\"a\",\"label\":\"A\",\"kind\":{\"type\":\"select\",\"options\":[]}}",
    ));
    refused(&form("{\"id\":\"a\",\"label\":\"A\",\"value\":\"x\",\"kind\":{\"type\":\"select\",\"options\":[\"y\"]}}"));
    refused(&form(
        "{\"id\":\"a\",\"label\":\"A\",\"value\":\"13/10/2026\",\"kind\":{\"type\":\"date\"}}",
    ));
    refused(&form(
        "{\"id\":\"a\",\"label\":\"A\",\"kind\":{\"type\":\"select\",\"options\":[\"y\"],\"extra\":1}}",
    ));
    refused("{\"kind\":\"tabs\",\"id\":\"t\",\"tabs\":[\"a\"],\"selected\":1}");
    refused("{\"kind\":\"status\",\"tone\":\"loud\",\"text\":\"x\"}");
}

#[test]
fn text_field_without_kind_still_reads() {
    let old = "{\"version\":1,\"root\":{\"kind\":\"form\",\"id\":\"f\",\"submit_label\":\"Go\",\"fields\":[{\"id\":\"a\",\"label\":\"A\"}]}}";
    let msg = WireMessage::from_json(old).unwrap();
    assert!(matches!(&msg.root, Node::Form { fields, .. } if fields[0].kind == FieldKind::Text));
}
