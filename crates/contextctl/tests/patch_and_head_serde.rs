//! `contextctl-patch-and-head-serde`: a patch and a maintained head cross a
//! process boundary as versioned JSON. A worker with no database serializes
//! them; the server that applies them reads them back to an equal value, and a
//! version this build does not know is refused by name.

use contextctl::maintained::{MaintainedState, MAINTAINED_HEAD_SCHEMA_VERSION};
use contextctl::schema::{ProjectionLifecycle, SectionKind};
use contextctl::template::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn section(id: &str, kind: SectionKind, required: bool) -> SectionDef {
    SectionDef {
        id: id.into(),
        kind,
        required,
        editors: BTreeSet::new(),
        input_selector: None,
        applicability: Applicability::Always,
        rules: vec![],
        max_bytes: None,
        fixed: None,
    }
}

fn briefing() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal, true);
    title.fixed = Some("Briefing".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = set(&["generator"]);
    summary.input_selector = Some("recent-sources".into());
    let mut notes = section("notes", SectionKind::Curated, false);
    notes.editors = set(&["curator"]);
    TemplateDef {
        id: "briefing".into(),
        revision: "t1".into(),
        sections: vec![title, summary, notes],
        invariants: vec![],
    }
}

fn ctx() -> Context {
    Context {
        attributes: BTreeMap::new(),
        inputs_present: BTreeSet::new(),
        selector_inputs: BTreeMap::from([("recent-sources".to_string(), set(&["src-1", "src-2"]))]),
    }
}

fn no_references() -> impl ReferenceResolver {
    |_: &str| None
}

fn patch(state: &ProjectionState, policy: BasePolicy, editor: &str, op: PatchOp) -> Patch {
    Patch {
        template_id: "briefing".into(),
        template_revision: "t1".into(),
        base_projection_revision: state.projection.revision.clone(),
        base_policy: policy,
        editor: editor.into(),
        ops: vec![op],
        incorporates: set(&["src-1"]),
    }
}

/// A head with the summary filled.
fn filled() -> ProjectionState {
    let draft = assemble(
        &briefing(),
        "weekly",
        ProjectionLifecycle::Maintained,
        &no_references(),
        &ctx(),
    )
    .unwrap();
    let p = patch(
        &draft,
        BasePolicy::ExactRevision,
        "generator",
        PatchOp::Add {
            section: "summary".into(),
            content: "Two things changed.".into(),
            inputs: vec!["src-1".into()],
        },
    );
    apply(&briefing(), &draft, &p, &ctx()).unwrap()
}

/// The same head with curator notes, so a remove has something to remove.
fn with_notes() -> ProjectionState {
    let base = filled();
    let p = patch(
        &base,
        BasePolicy::ExactRevision,
        "curator",
        PatchOp::Add {
            section: "notes".into(),
            content: "Keep the old link.".into(),
            inputs: vec![],
        },
    );
    apply(&briefing(), &base, &p, &ctx()).unwrap()
}

fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
    let text = serde_json::to_string(value).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn every_patch_op_under_both_base_policies_round_trips_and_applies_the_same() {
    let filled = filled();
    let notes = with_notes();
    for policy in [BasePolicy::ExactRevision, BasePolicy::TouchedSections] {
        let cases = [
            (
                &filled,
                "curator",
                PatchOp::Add {
                    section: "notes".into(),
                    content: "New note.".into(),
                    inputs: vec![],
                },
            ),
            (
                &filled,
                "generator",
                PatchOp::Replace {
                    section: "summary".into(),
                    content: "Three things changed.".into(),
                    base_digest: content_digest("Two things changed."),
                    inputs: vec!["src-2".into()],
                },
            ),
            (
                &notes,
                "curator",
                PatchOp::Remove {
                    section: "notes".into(),
                    base_digest: content_digest("Keep the old link."),
                },
            ),
        ];
        for (state, editor, op) in cases {
            let original = patch(state, policy, editor, op);
            let back = round_trip(&original);
            assert_eq!(back, original, "{policy:?}");
            let expected = apply(&briefing(), state, &original, &ctx());
            assert!(expected.is_ok(), "{policy:?}: {expected:?}");
            assert_eq!(
                apply(&briefing(), state, &back, &ctx()),
                expected,
                "{policy:?}"
            );
        }
    }
}

#[test]
fn a_rejection_and_its_reasons_round_trip() {
    let rejection = Rejection {
        reasons: vec![
            Reason::TemplateMismatch {
                patch: ("briefing".into(), "t2".into()),
                projection: ("briefing".into(), "t1".into()),
            },
            Reason::Conflict {
                section: "summary".into(),
                expected: Some("abc".into()),
                actual: None,
            },
            Reason::OverBudget {
                section: "summary".into(),
                limit: 10,
                actual: 12,
            },
        ],
    };
    assert_eq!(round_trip(&rejection), rejection);
}

fn head() -> MaintainedState {
    MaintainedState {
        projection: filled(),
        inputs: BTreeMap::from([
            ("src-1".to_string(), content_digest("one")),
            ("src-2".to_string(), content_digest("two")),
        ]),
        covered_through: 42,
    }
}

#[test]
fn a_maintained_head_with_inputs_and_coverage_round_trips() {
    let original = head();
    assert!(!original.inputs.is_empty());
    assert_eq!(original.covered_through, 42);
    assert_eq!(round_trip(&original), original);
}

fn with_version(mut value: Value, version: u64) -> Value {
    value["schema_version"] = json!(version);
    value
}

#[test]
fn an_unknown_schema_version_is_refused_by_name() {
    let p = patch(
        &filled(),
        BasePolicy::ExactRevision,
        "curator",
        PatchOp::Remove {
            section: "notes".into(),
            base_digest: "d".into(),
        },
    );
    let value = serde_json::to_value(&p).unwrap();
    assert_eq!(value["schema_version"], json!(PATCH_SCHEMA_VERSION));
    let err = serde_json::from_value::<Patch>(with_version(value, 999)).unwrap_err();
    assert!(err.to_string().contains("999"), "{err}");

    let value = serde_json::to_value(head()).unwrap();
    assert_eq!(
        value["schema_version"],
        json!(MAINTAINED_HEAD_SCHEMA_VERSION)
    );
    let err = serde_json::from_value::<MaintainedState>(with_version(value, 999)).unwrap_err();
    assert!(err.to_string().contains("999"), "{err}");
}

#[test]
fn a_document_with_no_schema_version_is_refused() {
    let mut value = serde_json::to_value(head()).unwrap();
    value.as_object_mut().unwrap().remove("schema_version");
    let err = serde_json::from_value::<MaintainedState>(value).unwrap_err();
    assert!(err.to_string().contains("schema_version"), "{err}");
}

// --- golden shapes: a renamed field or variant fails here -----------------

fn golden_patch() -> Patch {
    Patch {
        template_id: "briefing".into(),
        template_revision: "t1".into(),
        base_projection_revision: "r1".into(),
        base_policy: BasePolicy::TouchedSections,
        editor: "generator".into(),
        ops: vec![
            PatchOp::Add {
                section: "notes".into(),
                content: "n".into(),
                inputs: vec![],
            },
            PatchOp::Replace {
                section: "summary".into(),
                content: "s".into(),
                base_digest: "d1".into(),
                inputs: vec!["src-1".into()],
            },
            PatchOp::Remove {
                section: "risks".into(),
                base_digest: "d2".into(),
            },
        ],
        incorporates: set(&["src-1"]),
    }
}

fn golden_head() -> MaintainedState {
    MaintainedState {
        projection: ProjectionState {
            projection: Projection {
                id: "weekly".into(),
                revision: "r1".into(),
                template_id: "briefing".into(),
                template_revision: "t1".into(),
                lifecycle: ProjectionLifecycle::Maintained,
                sections: BTreeMap::from([("summary".to_string(), "s".to_string())]),
            },
            incorporated: set(&["src-1"]),
            certificate: None,
        },
        inputs: BTreeMap::from([("src-1".to_string(), "d1".to_string())]),
        covered_through: 7,
    }
}

#[test]
fn the_patch_json_shape_is_pinned() {
    let expected = json!({
        "schema_version": 1,
        "template_id": "briefing",
        "template_revision": "t1",
        "base_projection_revision": "r1",
        "base_policy": "touched_sections",
        "editor": "generator",
        "ops": [
            {"add": {"section": "notes", "content": "n", "inputs": []}},
            {"replace": {"section": "summary", "content": "s", "base_digest": "d1", "inputs": ["src-1"]}},
            {"remove": {"section": "risks", "base_digest": "d2"}}
        ],
        "incorporates": ["src-1"]
    });
    assert_eq!(serde_json::to_value(golden_patch()).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<Patch>(expected).unwrap(),
        golden_patch()
    );
}

#[test]
fn the_maintained_head_json_shape_is_pinned() {
    let expected = json!({
        "schema_version": 1,
        "projection": {
            "projection": {
                "id": "weekly",
                "revision": "r1",
                "template_id": "briefing",
                "template_revision": "t1",
                "lifecycle": "maintained",
                "sections": {"summary": "s"}
            },
            "incorporated": ["src-1"]
        },
        "inputs": {"src-1": "d1"},
        "covered_through": 7
    });
    assert_eq!(serde_json::to_value(golden_head()).unwrap(), expected);
    assert_eq!(
        serde_json::from_value::<MaintainedState>(expected).unwrap(),
        golden_head()
    );
}

#[test]
fn the_rejection_json_shape_is_pinned() {
    let rejection = Rejection {
        reasons: vec![Reason::TemplateMismatch {
            patch: ("briefing".into(), "t2".into()),
            projection: ("briefing".into(), "t1".into()),
        }],
    };
    let expected = json!({
        "reasons": [
            {"template_mismatch": {"patch": ["briefing", "t2"], "projection": ["briefing", "t1"]}}
        ]
    });
    assert_eq!(serde_json::to_value(&rejection).unwrap(), expected);
}
