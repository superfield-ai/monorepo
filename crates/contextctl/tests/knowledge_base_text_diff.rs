//! `contextctl-knowledge-base-text-diff`: the text an approver sees before
//! accepting a patch. One patch per `PatchOp` variant renders its expected
//! diff, section by section; fixed and untouched sections report unchanged;
//! a projection diffed with itself is empty.
//!
//! Defeat run: report a removed section as unchanged in `section_change`
//! (`src/template.rs`) and `a_remove_lists_every_removed_line` fails.

use contextctl::schema::{ProjectionLifecycle, SectionKind};
use contextctl::template::*;
use std::collections::BTreeSet;

fn names(n: &[&str]) -> BTreeSet<String> {
    n.iter().map(|s| s.to_string()).collect()
}

fn section(id: &str, kind: SectionKind) -> SectionDef {
    SectionDef {
        id: id.into(),
        kind,
        required: false,
        editors: BTreeSet::new(),
        input_selector: None,
        applicability: Applicability::Always,
        rules: vec![],
        max_bytes: None,
        fixed: None,
    }
}

fn template() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal);
    title.required = true;
    title.fixed = Some("Knowledge base".into());
    let mut policy = section("policy-link", SectionKind::Reference);
    policy.fixed = Some("policy:access".into());
    let mut facts = section("facts", SectionKind::Curated);
    facts.editors = names(&["curator"]);
    let mut notes = section("notes", SectionKind::Curated);
    notes.editors = names(&["curator"]);
    TemplateDef {
        id: "kb".into(),
        revision: "t1".into(),
        sections: vec![title, policy, facts, notes],
        invariants: vec![],
    }
}

fn ctx() -> Context {
    Context::default()
}

fn resolver() -> impl ReferenceResolver {
    |t: &str| (t == "policy:access").then(|| "Access policy\nrevision p1".to_string())
}

fn patch(state: &ProjectionState, ops: Vec<PatchOp>) -> Patch {
    Patch {
        template_id: "kb".into(),
        template_revision: "t1".into(),
        base_projection_revision: state.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "curator".into(),
        ops,
        incorporates: BTreeSet::new(),
    }
}

/// The base every test patches: fixed sections, plus facts and notes filled.
fn base() -> ProjectionState {
    let draft = assemble(
        &template(),
        "kb",
        ProjectionLifecycle::Pinned,
        &resolver(),
        &ctx(),
    )
    .unwrap();
    let p = patch(
        &draft,
        vec![
            PatchOp::Add {
                section: "facts".into(),
                content: "alpha\nbeta\ngamma".into(),
                inputs: vec![],
            },
            PatchOp::Add {
                section: "notes".into(),
                content: "keep\ndrop".into(),
                inputs: vec![],
            },
        ],
    );
    apply(&template(), &draft, &p, &ctx()).unwrap()
}

fn change<'a>(d: &'a KnowledgeDiff, id: &str) -> &'a SectionChange {
    &d.sections.iter().find(|s| s.section == id).unwrap().change
}

fn assert_unchanged(d: &KnowledgeDiff, ids: &[&str]) {
    for id in ids {
        assert_eq!(change(d, id), &SectionChange::Unchanged, "{id}");
    }
}

#[test]
fn a_projection_diffed_with_itself_is_empty() {
    let s = base();
    let d = diff_projections(&template(), &s.projection, &s.projection);
    assert!(d.is_empty());
    assert_eq!(d.changed().count(), 0);
    assert_eq!(d.render(), "");
    // Every template section is still listed, each unchanged, fixed ones marked.
    let ids: Vec<&str> = d.sections.iter().map(|s| s.section.as_str()).collect();
    assert_eq!(ids, ["title", "policy-link", "facts", "notes"]);
    let fixed: Vec<bool> = d.sections.iter().map(|s| s.fixed).collect();
    assert_eq!(fixed, [true, true, false, false]);
}

#[test]
fn an_add_lists_every_added_line() {
    let draft = assemble(
        &template(),
        "kb",
        ProjectionLifecycle::Pinned,
        &resolver(),
        &ctx(),
    )
    .unwrap();
    let p = patch(
        &draft,
        vec![PatchOp::Add {
            section: "notes".into(),
            content: "one\ntwo".into(),
            inputs: vec![],
        }],
    );
    let d = diff_patch(&template(), &draft, &p, &ctx()).unwrap();
    assert_eq!(
        change(&d, "notes"),
        &SectionChange::Added {
            lines: vec!["one".into(), "two".into()]
        }
    );
    assert_unchanged(&d, &["title", "policy-link", "facts"]);
    assert_eq!(d.render(), "## notes (added)\n+one\n+two\n\n");
}

#[test]
fn a_replace_shows_its_line_diff() {
    let s = base();
    let p = patch(
        &s,
        vec![PatchOp::Replace {
            section: "facts".into(),
            content: "alpha\nBETA\ngamma\ndelta".into(),
            base_digest: content_digest("alpha\nbeta\ngamma"),
            inputs: vec![],
        }],
    );
    let d = diff_patch(&template(), &s, &p, &ctx()).unwrap();
    assert_eq!(
        change(&d, "facts"),
        &SectionChange::Replaced {
            lines: vec![
                DiffLine::Same("alpha".into()),
                DiffLine::Removed("beta".into()),
                DiffLine::Added("BETA".into()),
                DiffLine::Same("gamma".into()),
                DiffLine::Added("delta".into()),
            ]
        }
    );
    assert_unchanged(&d, &["title", "policy-link", "notes"]);
    assert_eq!(
        d.render(),
        "## facts (replaced)\n alpha\n-beta\n+BETA\n gamma\n+delta\n\n"
    );
}

#[test]
fn a_remove_lists_every_removed_line() {
    let s = base();
    let p = patch(
        &s,
        vec![PatchOp::Remove {
            section: "notes".into(),
            base_digest: content_digest("keep\ndrop"),
        }],
    );
    let d = diff_patch(&template(), &s, &p, &ctx()).unwrap();
    assert_eq!(
        change(&d, "notes"),
        &SectionChange::Removed {
            lines: vec!["keep".into(), "drop".into()]
        }
    );
    assert_unchanged(&d, &["title", "policy-link", "facts"]);
    assert_eq!(d.render(), "## notes (removed)\n-keep\n-drop\n\n");
}

#[test]
fn a_rejected_patch_has_no_diff_only_its_reasons() {
    let s = base();
    let p = patch(
        &s,
        vec![PatchOp::Replace {
            section: "title".into(),
            content: "Hijacked".into(),
            base_digest: content_digest("Knowledge base"),
            inputs: vec![],
        }],
    );
    let r = diff_patch(&template(), &s, &p, &ctx()).unwrap_err();
    assert_eq!(
        r.reasons,
        vec![Reason::FixedSection {
            section: "title".into()
        }]
    );
}

#[test]
fn two_revisions_diff_directly_including_a_section_the_template_does_not_name() {
    let before = base().projection;
    let mut after = before.clone();
    after
        .sections
        .insert("facts".into(), "alpha\nbeta\ngamma\n".into());
    after.sections.insert("stray".into(), "x".into());
    let d = diff_projections(&template(), &before, &after);
    // A trailing newline alone is a text change: reported, every line the same.
    assert_eq!(
        change(&d, "facts"),
        &SectionChange::Replaced {
            lines: vec![
                DiffLine::Same("alpha".into()),
                DiffLine::Same("beta".into()),
                DiffLine::Same("gamma".into()),
            ]
        }
    );
    assert_eq!(
        d.sections.last().unwrap(),
        &SectionDiff {
            section: "stray".into(),
            fixed: false,
            change: SectionChange::Added {
                lines: vec!["x".into()]
            },
        }
    );
    assert_unchanged(&d, &["title", "policy-link", "notes"]);
}
