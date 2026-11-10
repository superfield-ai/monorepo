//! `ctx-template-patches`: structured templates, atomic section patches that
//! preserve untouched bytes, pinned and ephemeral lifecycles, and explicit
//! template migration (`docs/contextctl/architecture.md` §9.2).

use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::NamespaceStore;
use contextctl::template::*;
use std::collections::{BTreeMap, BTreeSet};

fn editors(names: &[&str]) -> BTreeSet<String> {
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
    let mut policy = section("policy-link", SectionKind::Reference, true);
    policy.fixed = Some("policy:access".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = editors(&["generator"]);
    summary.input_selector = Some("recent-sources".into());
    summary.rules = vec![Rule::NonEmpty, Rule::MaxLines(5)];
    summary.max_bytes = Some(200);
    let mut notes = section("notes", SectionKind::Curated, false);
    notes.editors = editors(&["curator"]);
    let mut risks = section("risks", SectionKind::Curated, false);
    risks.editors = editors(&["curator"]);
    risks.applicability = Applicability::Attribute {
        name: "audience".into(),
        equals: "internal".into(),
    };
    TemplateDef {
        id: "briefing".into(),
        revision: "t1".into(),
        sections: vec![title, policy, summary, notes, risks],
        invariants: vec![Invariant::MaxTotalBytes(600)],
    }
}

fn ctx() -> Context {
    Context {
        attributes: BTreeMap::from([("audience".to_string(), "internal".to_string())]),
        inputs_present: BTreeSet::new(),
        selector_inputs: BTreeMap::from([(
            "recent-sources".to_string(),
            editors(&["src-1", "src-2"]),
        )]),
    }
}

fn resolver() -> impl ReferenceResolver {
    |target: &str| (target == "policy:access").then(|| "Access policy: revision p1".to_string())
}

fn draft(lifecycle: ProjectionLifecycle) -> ProjectionState {
    assemble(&briefing(), "weekly", lifecycle, &resolver(), &ctx()).unwrap()
}

fn patch(state: &ProjectionState, editor: &str, ops: Vec<PatchOp>) -> Patch {
    Patch {
        template_id: "briefing".into(),
        template_revision: "t1".into(),
        base_projection_revision: state.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: editor.into(),
        ops,
        incorporates: BTreeSet::new(),
    }
}

fn add(section: &str, content: &str, inputs: &[&str]) -> PatchOp {
    PatchOp::Add {
        section: section.into(),
        content: content.into(),
        inputs: inputs.iter().map(|s| s.to_string()).collect(),
    }
}

fn replace(section: &str, content: &str, base: &str) -> PatchOp {
    PatchOp::Replace {
        section: section.into(),
        content: content.into(),
        base_digest: content_digest(base),
        inputs: vec![],
    }
}

/// A valid first fill: the generator writes the required summary.
fn filled() -> ProjectionState {
    let state = draft(ProjectionLifecycle::Pinned);
    let mut p = patch(
        &state,
        "generator",
        vec![add("summary", "Two things changed.", &["src-1"])],
    );
    p.incorporates = editors(&["src-1"]);
    apply(&briefing(), &state, &p, &ctx()).unwrap()
}

fn reasons(r: Result<ProjectionState, Rejection>) -> Vec<Reason> {
    r.expect_err("the candidate must be rejected").reasons
}

#[test]
fn a_malformed_template_is_described_not_used() {
    let mut t = briefing();
    t.sections
        .push(section("title", SectionKind::Curated, false)); // duplicate id, no editor
    t.sections[0].editors = editors(&["someone"]); // a literal with an editor
    t.sections[1].fixed = None; // a reference with no target
    t.sections[3].editors = editors(&["curator", ASSEMBLER]);
    t.sections[3].input_selector = Some("x".into()); // selector on a curated section
    t.invariants
        .push(Invariant::AtLeastOneOf(vec!["ghost".into()]));
    let problems = t.check().unwrap_err().join("\n");
    for needle in [
        "appears twice",
        "no editors",
        "needs fixed content",
        "names the assembler",
        "not generated",
        "unknown section",
    ] {
        assert!(problems.contains(needle), "{needle}: {problems}");
    }
    assert!(briefing().check().is_ok());
    // Nothing is assembled from a template that does not check.
    assert!(assemble(&t, "p", ProjectionLifecycle::Ephemeral, &resolver(), &ctx()).is_err());
}

#[test]
fn trusted_assembly_fills_fixed_sections_and_leaves_the_rest_for_validation_to_demand() {
    let state = draft(ProjectionLifecycle::Pinned);
    let p = &state.projection;
    assert_eq!(p.sections["title"], "Briefing");
    assert_eq!(p.sections["policy-link"], "Access policy: revision p1");
    assert!(!p.sections.contains_key("summary"));
    let missing = validate_document(&briefing(), p, &ctx());
    assert_eq!(
        missing,
        vec![Reason::RequiredMissing {
            section: "summary".into()
        }]
    );
    // A reference that does not resolve stops assembly, by section.
    let bad = |_: &str| None::<String>;
    let err = assemble(
        &briefing(),
        "p",
        ProjectionLifecycle::Ephemeral,
        &bad,
        &ctx(),
    )
    .unwrap_err();
    assert!(err[0].contains("policy-link"), "{err:?}");
    // Markdown is a rendering: headings come from ids, in template order.
    let md = render_markdown(&briefing(), &filled().projection);
    assert_eq!(
        md,
        "## title\nBriefing\n\n## policy-link\nAccess policy: revision p1\n\n## summary\nTwo things changed.\n\n"
    );
}

#[test]
fn an_accepted_patch_advances_the_projection_and_preserves_untouched_bytes_exactly() {
    let t = briefing();
    let state = filled();
    // The curator writes a note, with unusual bytes that must survive.
    let notes = "  curator's note\twith tabs,\ntrailing spaces   \n\n  and a final line ";
    let p = patch(&state, "curator", vec![add("notes", notes, &[])]);
    let next = apply(&t, &state, &p, &ctx()).unwrap();
    assert_ne!(next.projection.revision, state.projection.revision);
    assert_eq!(next.projection.sections["notes"], notes);
    // The generator refreshes only its section; the curator's bytes are untouched.
    let mut refresh = patch(
        &next,
        "generator",
        vec![replace(
            "summary",
            "Three things changed.",
            "Two things changed.",
        )],
    );
    refresh.incorporates = editors(&["src-2"]);
    let after = apply(&t, &next, &refresh, &ctx()).unwrap();
    assert_eq!(
        after.projection.sections["notes"].as_bytes(),
        notes.as_bytes()
    );
    assert_eq!(
        after.projection.sections["title"],
        state.projection.sections["title"]
    );
    assert_eq!(
        after.projection.sections["summary"],
        "Three things changed."
    );
    assert_eq!(
        after.incorporated,
        editors(&["src-1", "src-2"]),
        "coverage only grows through accepted patches"
    );
    // The state the patch was applied to is unchanged.
    assert_eq!(next.projection.sections["summary"], "Two things changed.");
}

#[test]
fn a_patch_touching_a_fixed_unknown_or_unauthorized_section_is_rejected_whole_and_nothing_is_incorporated(
) {
    let t = briefing();
    let state = filled();
    let valid = replace("summary", "Rewritten.", "Two things changed.");
    let cases: Vec<(PatchOp, Reason)> = vec![
        (
            replace("title", "Hijacked", "Briefing"),
            Reason::FixedSection {
                section: "title".into(),
            },
        ),
        (
            PatchOp::Remove {
                section: "policy-link".into(),
                base_digest: content_digest("Access policy: revision p1"),
            },
            Reason::FixedSection {
                section: "policy-link".into(),
            },
        ),
        (
            add("not-a-section", "x", &[]),
            Reason::UnknownSection {
                section: "not-a-section".into(),
            },
        ),
        (
            replace("notes", "x", ""),
            Reason::Unauthorized {
                section: "notes".into(),
                editor: "generator".into(),
            },
        ),
    ];
    for (bad, expected) in cases {
        let mut p = patch(&state, "generator", vec![valid.clone(), bad]);
        p.incorporates = editors(&["src-9", "src-10"]);
        let rejection = apply(&t, &state, &p, &ctx()).expect_err("rejected as a whole");
        assert!(
            rejection.reasons.contains(&expected),
            "{expected:?} in {:?}",
            rejection.reasons
        );
        // The valid operation beside it was not applied, and no input counts as incorporated.
        assert_eq!(state.projection.sections["summary"], "Two things changed.");
        assert_eq!(state.incorporated, editors(&["src-1"]));
    }
    // A curator may not write the generator's section.
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "curator",
            vec![replace("summary", "x", "Two things changed.")],
        ),
        &ctx(),
    ));
    assert_eq!(
        r,
        vec![Reason::Unauthorized {
            section: "summary".into(),
            editor: "curator".into()
        }]
    );
    // Nobody is authorised by naming themselves the assembler.
    let r = reasons(apply(
        &t,
        &state,
        &patch(&state, ASSEMBLER, vec![replace("title", "x", "Briefing")]),
        &ctx(),
    ));
    assert_eq!(
        r,
        vec![Reason::FixedSection {
            section: "title".into()
        }]
    );
}

#[test]
fn applicability_selectors_duplicates_and_required_sections_are_enforced() {
    let t = briefing();
    let state = filled();
    // "risks" applies to internal audiences only.
    let mut external = ctx();
    external
        .attributes
        .insert("audience".into(), "external".into());
    let r = reasons(apply(
        &t,
        &state,
        &patch(&state, "curator", vec![add("risks", "x", &[])]),
        &external,
    ));
    assert!(
        r.contains(&Reason::NotApplicable {
            section: "risks".into()
        }),
        "{r:?}"
    );
    // An input outside the section's selector.
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![replace("summary", "x", "Two things changed.")],
        )
        .with_inputs(&["src-99"]),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::InputNotSelected {
            section: "summary".into(),
            input: "src-99".into()
        }),
        "{r:?}"
    );
    // Inputs on a section that has no selector.
    let r = reasons(apply(
        &t,
        &state,
        &patch(&state, "curator", vec![add("notes", "x", &["src-1"])]),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::InputNotSelected {
            section: "notes".into(),
            input: "src-1".into()
        }),
        "{r:?}"
    );
    // Two operations on one section.
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "curator",
            vec![add("notes", "a", &[]), add("notes", "b", &[])],
        ),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::DuplicateOperation {
            section: "notes".into()
        }),
        "{r:?}"
    );
    // A required section cannot be removed.
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![PatchOp::Remove {
                section: "summary".into(),
                base_digest: content_digest("Two things changed."),
            }],
        ),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::RequiredRemoved {
            section: "summary".into()
        }),
        "{r:?}"
    );
    // The patch must name this template revision.
    let mut stale = patch(&state, "curator", vec![add("notes", "x", &[])]);
    stale.template_revision = "t0".into();
    let r = reasons(apply(&t, &state, &stale, &ctx()));
    assert!(matches!(r[0], Reason::TemplateMismatch { .. }), "{r:?}");
}

trait WithInputs {
    fn with_inputs(self, inputs: &[&str]) -> Self;
}

impl WithInputs for Patch {
    fn with_inputs(mut self, inputs: &[&str]) -> Self {
        for op in &mut self.ops {
            match op {
                PatchOp::Add { inputs: i, .. } | PatchOp::Replace { inputs: i, .. } => {
                    *i = inputs.iter().map(|s| s.to_string()).collect();
                }
                PatchOp::Remove { .. } => {}
            }
        }
        self
    }
}

#[test]
fn concurrent_curator_changes_conflict_by_section_and_exact_revision_is_strict_unless_relaxed() {
    let t = briefing();
    let state = filled();
    // The curator adds a note while a generator patch is in flight.
    let curated = apply(
        &t,
        &state,
        &patch(&state, "curator", vec![add("notes", "curator work", &[])]),
        &ctx(),
    )
    .unwrap();
    let generator_patch = |base: &ProjectionState, policy: BasePolicy| {
        let mut p = patch(
            base,
            "generator",
            vec![replace("summary", "Fresh summary.", "Two things changed.")],
        );
        p.base_policy = policy;
        p
    };
    // Exact revision: the projection moved, so the patch is out of date.
    let r = reasons(apply(
        &t,
        &curated,
        &generator_patch(&state, BasePolicy::ExactRevision),
        &ctx(),
    ));
    assert!(matches!(r[0], Reason::BaseRevisionMismatch { .. }), "{r:?}");
    // Touched-section policy: the curator changed something else, so it applies
    // and the curator's bytes come through untouched.
    let merged = apply(
        &t,
        &curated,
        &generator_patch(&state, BasePolicy::TouchedSections),
        &ctx(),
    )
    .unwrap();
    assert_eq!(merged.projection.sections["notes"], "curator work");
    assert_eq!(merged.projection.sections["summary"], "Fresh summary.");
    // The curator changed the very section the patch is based on: a conflict.
    let curator_edits_summary_owner = apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![replace(
                "summary",
                "Edited meanwhile.",
                "Two things changed.",
            )],
        ),
        &ctx(),
    )
    .unwrap();
    let r = reasons(apply(
        &t,
        &curator_edits_summary_owner,
        &generator_patch(&state, BasePolicy::TouchedSections),
        &ctx(),
    ));
    assert_eq!(
        r,
        vec![Reason::Conflict {
            section: "summary".into(),
            expected: Some(content_digest("Two things changed.")),
            actual: Some(content_digest("Edited meanwhile.")),
        }]
    );
    // Add where something now exists, and replace where nothing is.
    let r = reasons(apply(
        &t,
        &curated,
        &patch(&curated, "curator", vec![add("notes", "again", &[])]),
        &ctx(),
    ));
    assert!(
        matches!(
            &r[0],
            Reason::Conflict {
                expected: None,
                actual: Some(_),
                ..
            }
        ),
        "{r:?}"
    );
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "curator",
            vec![replace("notes", "x", "was never there")],
        ),
        &ctx(),
    ));
    assert!(
        matches!(&r[0], Reason::Conflict { actual: None, .. }),
        "{r:?}"
    );
}

#[test]
fn rules_budgets_and_whole_document_invariants_reject_the_candidate() {
    let t = briefing();
    let state = filled();
    let long = (0..6)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![replace("summary", &long, "Two things changed.")],
        ),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::RuleFailed {
            section: "summary".into(),
            rule: "max_lines(5)".into()
        }),
        "{r:?}"
    );
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![replace("summary", "   ", "Two things changed.")],
        ),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::RuleFailed {
            section: "summary".into(),
            rule: "non_empty".into()
        }),
        "{r:?}"
    );
    let wide = "w".repeat(201);
    let r = reasons(apply(
        &t,
        &state,
        &patch(
            &state,
            "generator",
            vec![replace("summary", &wide, "Two things changed.")],
        ),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::OverBudget {
            section: "summary".into(),
            limit: 200,
            actual: 201
        }),
        "{r:?}"
    );
    // Each section is within its own limit, but the document is over its total.
    let big_note = "n".repeat(560);
    let r = reasons(apply(
        &t,
        &state,
        &patch(&state, "curator", vec![add("notes", &big_note, &[])]),
        &ctx(),
    ));
    assert!(
        r.contains(&Reason::InvariantFailed {
            invariant: "max_total_bytes(600)".into()
        }),
        "{r:?}"
    );
}

#[test]
fn a_rejected_patch_is_all_or_nothing_even_when_most_of_it_is_valid() {
    let t = briefing();
    let state = filled();
    let before = state.clone();
    let p = patch(
        &state,
        "curator",
        vec![
            add("notes", "good note", &[]),
            add("risks", "good risk", &[]),
            replace("summary", "not yours", "Two things changed."),
        ],
    );
    let r = reasons(apply(&t, &state, &p, &ctx()));
    assert_eq!(
        r,
        vec![Reason::Unauthorized {
            section: "summary".into(),
            editor: "curator".into()
        }]
    );
    assert_eq!(state, before, "no part of the candidate was kept");
}

fn store(name: &str) -> (std::path::PathBuf, NamespaceStore) {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-template-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, s)
}

#[test]
fn ephemeral_projections_are_never_retained_pinned_ones_round_trip_and_maintained_refresh_is_disabled(
) {
    let (dir, store) = store("lifecycle");
    // Ephemeral: producing one leaves no trace in the store.
    let ephemeral = {
        let state = draft(ProjectionLifecycle::Ephemeral);
        let p = patch(
            &state,
            "generator",
            vec![add("summary", "Throwaway.", &["src-1"])],
        );
        apply(&briefing(), &state, &p, &ctx()).unwrap()
    };
    let head = store.head_commit_seq();
    assert!(matches!(
        retain_pinned(&store, &ephemeral, None, "test"),
        Err(LifecycleError::EphemeralNotRetained)
    ));
    assert_eq!(store.head_commit_seq(), head);
    assert!(load_pinned(&store, "weekly").unwrap().is_none());

    // Pinned: retained as a revision and read back whole, incorporated inputs included.
    let pinned = filled();
    let seq = retain_pinned(&store, &pinned, None, "test").unwrap();
    assert!(seq > head);
    assert_eq!(load_pinned(&store, "weekly").unwrap().unwrap(), pinned);
    // The next revision must name the head it was based on.
    let next = apply(
        &briefing(),
        &pinned,
        &patch(&pinned, "curator", vec![add("notes", "n", &[])]),
        &ctx(),
    )
    .unwrap();
    assert!(
        retain_pinned(&store, &next, None, "test").is_err(),
        "a stale base is refused by the store"
    );
    retain_pinned(&store, &next, Some(&pinned.projection.revision), "test").unwrap();
    assert_eq!(load_pinned(&store, "weekly").unwrap().unwrap(), next);

    // Maintained: retained nowhere, and refresh names its prerequisite.
    let mut maintained = filled();
    maintained.projection.lifecycle = ProjectionLifecycle::Maintained;
    assert!(matches!(
        retain_pinned(&store, &maintained, None, "test"),
        Err(LifecycleError::NotPinned(_))
    ));
    let err = refresh_maintained(&maintained).unwrap_err();
    assert!(matches!(
        err,
        LifecycleError::MaintainedRefreshDisabled {
            requires: "ctx-maintained-projections"
        }
    ));
    assert!(err.to_string().contains("ctx-maintained-projections"));
    let _ = std::fs::remove_dir_all(&dir);
}

fn briefing_v2() -> TemplateDef {
    let mut t = briefing();
    t.revision = "t2".into();
    // "notes" is renamed "commentary"; a new required section appears; "risks" goes.
    t.sections[3].id = "commentary".into();
    let mut owner = section("owner", SectionKind::Curated, true);
    owner.editors = editors(&["curator"]);
    t.sections.push(owner);
    t.sections.retain(|s| s.id != "risks");
    t
}

fn migration(steps: Vec<MigrationStep>) -> Migration {
    Migration {
        from: ("briefing".into(), "t1".into()),
        to: ("briefing".into(), "t2".into()),
        steps,
    }
}

#[test]
fn migration_is_explicit_checked_and_carries_curated_bytes_over_unchanged() {
    let t1 = briefing();
    let t2 = briefing_v2();
    let mut state = filled();
    let curated = " curated  text\twith odd bytes \n";
    state = apply(
        &t1,
        &state,
        &patch(
            &state,
            "curator",
            vec![add("notes", curated, &[]), add("risks", "a risk", &[])],
        ),
        &ctx(),
    )
    .unwrap();
    let steps = vec![
        MigrationStep::Rename {
            from: "notes".into(),
            to: "commentary".into(),
        },
        MigrationStep::Drop {
            section: "risks".into(),
            acknowledge_loss: true,
        },
        MigrationStep::Supply {
            section: "owner".into(),
            content: "platform team".into(),
        },
    ];
    let migrated = migrate(
        &t1,
        &t2,
        &state,
        &migration(steps.clone()),
        &resolver(),
        &ctx(),
    )
    .unwrap();
    assert_eq!(migrated.projection.template_revision, "t2");
    assert_eq!(
        migrated.projection.sections["commentary"].as_bytes(),
        curated.as_bytes()
    );
    assert_eq!(
        migrated.projection.sections["summary"],
        "Two things changed."
    );
    assert_eq!(migrated.projection.sections["owner"], "platform team");
    assert!(!migrated.projection.sections.contains_key("risks"));
    assert!(validate_document(&t2, &migrated.projection, &ctx()).is_empty());
    assert_eq!(migrated.incorporated, state.incorporated);
    // The original is unchanged, and patches built for the old revision no longer apply.
    assert_eq!(state.projection.template_revision, "t1");
    let stale_patch = patch(&migrated, "curator", vec![]);
    assert!(matches!(
        reasons(apply(&t2, &migrated, &stale_patch, &ctx()))[0],
        Reason::TemplateMismatch { .. }
    ));

    // Refusals, each leaving the state as it was.
    let refuse = |steps: Vec<MigrationStep>| {
        migrate(&t1, &t2, &state, &migration(steps), &resolver(), &ctx()).unwrap_err()
    };
    // Losing curated content must be acknowledged.
    let r = refuse(vec![
        MigrationStep::Rename {
            from: "notes".into(),
            to: "commentary".into(),
        },
        MigrationStep::Drop {
            section: "risks".into(),
            acknowledge_loss: false,
        },
        MigrationStep::Supply {
            section: "owner".into(),
            content: "x".into(),
        },
    ]);
    assert!(
        r.contains(&MigrationReason::LossNotAcknowledged {
            section: "risks".into()
        }),
        "{r:?}"
    );
    // Content with no home and no step is not silently dropped.
    let r = refuse(vec![
        MigrationStep::Drop {
            section: "risks".into(),
            acknowledge_loss: true,
        },
        MigrationStep::Supply {
            section: "owner".into(),
            content: "x".into(),
        },
    ]);
    assert!(
        r.contains(&MigrationReason::Unaccounted {
            section: "notes".into()
        }),
        "{r:?}"
    );
    // A required section nobody supplies fails the whole document.
    let r = refuse(vec![
        MigrationStep::Rename {
            from: "notes".into(),
            to: "commentary".into(),
        },
        MigrationStep::Drop {
            section: "risks".into(),
            acknowledge_loss: true,
        },
    ]);
    assert!(
        matches!(&r[0], MigrationReason::Document(d) if d.contains(&Reason::RequiredMissing { section: "owner".into() })),
        "{r:?}"
    );
    // A step naming a section that does not exist.
    let r = refuse(vec![MigrationStep::Drop {
        section: "ghost".into(),
        acknowledge_loss: true,
    }]);
    assert!(
        r.contains(&MigrationReason::UnknownStepTarget {
            section: "ghost".into()
        }),
        "{r:?}"
    );
    // Not the template the projection is on, nor the one asked for.
    let wrong = Migration {
        from: ("briefing".into(), "t0".into()),
        to: ("briefing".into(), "t2".into()),
        steps: steps.clone(),
    };
    assert_eq!(
        migrate(&t1, &t2, &state, &wrong, &resolver(), &ctx()).unwrap_err(),
        vec![MigrationReason::NotFromThisTemplate]
    );
    let wrong_to = Migration {
        from: ("briefing".into(), "t1".into()),
        to: ("briefing".into(), "t9".into()),
        steps,
    };
    assert!(migrate(&t1, &t2, &state, &wrong_to, &resolver(), &ctx())
        .unwrap_err()
        .contains(&MigrationReason::NotToThisTemplate));
}

#[test]
fn a_migration_that_changes_who_may_write_a_section_is_refused() {
    let t1 = briefing();
    let mut t2 = briefing();
    t2.revision = "t2".into();
    // "notes" turns into a generated section: curator work would become machine-owned.
    t2.sections[3].kind = SectionKind::Generated;
    t2.sections[3].editors = editors(&["generator"]);
    let state = apply(
        &t1,
        &filled(),
        &patch(
            &filled(),
            "curator",
            vec![add("notes", "curator text", &[])],
        ),
        &ctx(),
    )
    .unwrap();
    let r = migrate(&t1, &t2, &state, &migration(vec![]), &resolver(), &ctx()).unwrap_err();
    assert!(
        r.contains(&MigrationReason::KindChanged {
            section: "notes".into(),
            from: SectionKind::Curated,
            to: SectionKind::Generated
        }),
        "{r:?}"
    );
}
