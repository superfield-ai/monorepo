//! Structured templates and atomic section patches (`ctx-template-patches`,
//! `docs/contextctl/architecture.md` §9.2).
//!
//! A template is data, not a prompt: sections with stable ids, a kind
//! (`literal`, `reference`, `curated`, `generated`), requiredness, the set of
//! principals allowed to edit them, an input selector, an applicability
//! condition, validation rules and a budget. Markdown is one rendering of it
//! ([`render_markdown`]). A model cannot reinterpret a heading as a permission,
//! because permissions live in the template and are looked up by section id.
//!
//! Fixed content (`literal`) and reference slots are resolved by trusted
//! assembly ([`assemble`]); a patch can never touch them. An executor edits a
//! projection by returning a [`Patch`]: typed add, replace and remove
//! operations against allowed section ids, each replace and remove naming the
//! digest of the content it is based on. [`apply`] either returns the new
//! projection or rejects the candidate as a whole, listing every reason: it
//! never drops the invalid edits and keeps the rest, and it never marks the
//! inputs of a rejected candidate incorporated. Untouched sections come through
//! byte for byte, so concurrent curator work is preserved.
//!
//! Ephemeral projections are never retained; pinned ones are written to the
//! namespace store; maintained refresh is disabled until its qualification
//! prerequisite (`ctx-maintained-projections`) exists. Moving to another
//! template revision is an explicit, checked [`migrate`].

use crate::schema::{validate_identifier, ProjectionLifecycle, SectionKind};
use crate::sha256_hex;
use crate::store::{CommitRequest, ContextStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The role trusted assembly acts as. It is never an editor of any section.
pub const ASSEMBLER: &str = "trusted-assembly";

/// When a section applies. A section that does not apply must be absent and
/// cannot be required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Applicability {
    Always,
    /// The context attribute `name` equals `equals`.
    Attribute {
        name: String,
        equals: String,
    },
    /// The named input is present in the context.
    InputPresent {
        input: String,
    },
}

/// A bounded, typed validation rule. There are no scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    NonEmpty,
    MaxBytes(usize),
    MaxLines(usize),
    MustContain(String),
    MustNotContain(String),
}

impl Rule {
    fn holds(&self, content: &str) -> bool {
        match self {
            Rule::NonEmpty => !content.trim().is_empty(),
            Rule::MaxBytes(n) => content.len() <= *n,
            Rule::MaxLines(n) => content.lines().count() <= *n,
            Rule::MustContain(s) => content.contains(s.as_str()),
            Rule::MustNotContain(s) => !content.contains(s.as_str()),
        }
    }

    fn name(&self) -> String {
        match self {
            Rule::NonEmpty => "non_empty".into(),
            Rule::MaxBytes(n) => format!("max_bytes({n})"),
            Rule::MaxLines(n) => format!("max_lines({n})"),
            Rule::MustContain(_) => "must_contain".into(),
            Rule::MustNotContain(_) => "must_not_contain".into(),
        }
    }
}

/// A whole-document rule, checked after every patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Invariant {
    MaxTotalBytes(usize),
    /// At least one of these sections is present.
    AtLeastOneOf(Vec<String>),
    /// Either all of these sections are present or none is.
    AllOrNone(Vec<String>),
}

impl Invariant {
    fn name(&self) -> String {
        match self {
            Invariant::MaxTotalBytes(n) => format!("max_total_bytes({n})"),
            Invariant::AtLeastOneOf(s) => format!("at_least_one_of({})", s.join(",")),
            Invariant::AllOrNone(s) => format!("all_or_none({})", s.join(",")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionDef {
    pub id: String,
    pub kind: SectionKind,
    pub required: bool,
    /// Principals allowed to patch the section. Empty for `literal` and
    /// `reference`: only trusted assembly writes those.
    #[serde(default)]
    pub editors: BTreeSet<String>,
    /// The selector whose inputs a generated section may be built from.
    #[serde(default)]
    pub input_selector: Option<String>,
    pub applicability: Applicability,
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Most bytes the section may hold.
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// A literal's content, or a reference's target id.
    #[serde(default)]
    pub fixed: Option<String>,
}

impl SectionDef {
    fn fixed_kind(&self) -> bool {
        matches!(self.kind, SectionKind::Literal | SectionKind::Reference)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateDef {
    pub id: String,
    pub revision: String,
    pub sections: Vec<SectionDef>,
    #[serde(default)]
    pub invariants: Vec<Invariant>,
}

impl TemplateDef {
    pub fn section(&self, id: &str) -> Option<&SectionDef> {
        self.sections.iter().find(|s| s.id == id)
    }

    /// Whether the template itself is well formed.
    pub fn check(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if validate_identifier("template", &self.id).is_err() {
            problems.push("the template id is not a valid identifier".to_string());
        }
        if validate_identifier("revision", &self.revision).is_err() {
            problems.push("the template revision is not a valid identifier".to_string());
        }
        let mut seen = BTreeSet::new();
        for s in &self.sections {
            if validate_identifier("section", &s.id).is_err() {
                problems.push(format!("section id {:?} is not a valid identifier", s.id));
            }
            if !seen.insert(s.id.as_str()) {
                problems.push(format!("section id {:?} appears twice", s.id));
            }
            if s.fixed_kind() {
                if !s.editors.is_empty() {
                    problems.push(format!(
                        "{:?} is {:?}: only trusted assembly writes it, so it has no editors",
                        s.id, s.kind
                    ));
                }
                if s.fixed.is_none() {
                    problems.push(format!(
                        "{:?} is {:?} and needs fixed content",
                        s.id, s.kind
                    ));
                }
            } else {
                if s.editors.is_empty() {
                    problems.push(format!("{:?} is {:?} and names no editor", s.id, s.kind));
                }
                if s.editors.contains(ASSEMBLER) {
                    problems.push(format!("{:?} names the assembler as an editor", s.id));
                }
                if s.fixed.is_some() {
                    problems.push(format!(
                        "{:?} is {:?} and cannot carry fixed content",
                        s.id, s.kind
                    ));
                }
            }
            if s.input_selector.is_some() && s.kind != SectionKind::Generated {
                problems.push(format!(
                    "{:?} has an input selector but is not generated",
                    s.id
                ));
            }
        }
        for inv in &self.invariants {
            let names: Vec<&String> = match inv {
                Invariant::MaxTotalBytes(_) => Vec::new(),
                Invariant::AtLeastOneOf(s) | Invariant::AllOrNone(s) => s.iter().collect(),
            };
            for n in names {
                if self.section(n).is_none() {
                    problems.push(format!(
                        "invariant {} names the unknown section {n:?}",
                        inv.name()
                    ));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }
}

/// What a section's applicability, selectors and the assembly of references are
/// decided against.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub attributes: BTreeMap<String, String>,
    pub inputs_present: BTreeSet<String>,
    /// For each selector, the inputs it admits.
    pub selector_inputs: BTreeMap<String, BTreeSet<String>>,
}

impl Context {
    fn applies(&self, a: &Applicability) -> bool {
        match a {
            Applicability::Always => true,
            Applicability::Attribute { name, equals } => self.attributes.get(name) == Some(equals),
            Applicability::InputPresent { input } => self.inputs_present.contains(input),
        }
    }
}

// --- projections -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub id: String,
    pub revision: String,
    pub template_id: String,
    pub template_revision: String,
    pub lifecycle: ProjectionLifecycle,
    /// Section id to its exact content.
    pub sections: BTreeMap<String, String>,
}

/// A projection with the inputs it has incorporated. Coverage only ever grows
/// through an accepted patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionState {
    pub projection: Projection,
    pub incorporated: BTreeSet<String>,
    /// What the projection was built from. A purge of any source it depends on
    /// withdraws it (`ctx-purge-withdrawal`); freshness validates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<crate::freshness::DependencyCertificate>,
}

impl ProjectionState {
    pub fn with_certificate(
        mut self,
        certificate: crate::freshness::DependencyCertificate,
    ) -> Self {
        self.certificate = Some(certificate);
        self
    }
}

pub fn content_digest(content: &str) -> String {
    sha256_hex(content.as_bytes())
}

/// Resolves reference slots. Trusted: only [`assemble`] and [`migrate`] call it.
pub trait ReferenceResolver {
    fn resolve(&self, target: &str) -> Option<String>;
}

impl<F: Fn(&str) -> Option<String>> ReferenceResolver for F {
    fn resolve(&self, target: &str) -> Option<String> {
        self(target)
    }
}

/// A draft projection holding the template's fixed content: literals as
/// written, references resolved. Curated and generated sections start absent,
/// so the draft usually fails whole-document validation until they are filled.
pub fn assemble(
    template: &TemplateDef,
    projection_id: &str,
    lifecycle: ProjectionLifecycle,
    resolver: &dyn ReferenceResolver,
    ctx: &Context,
) -> Result<ProjectionState, Vec<String>> {
    template.check()?;
    let mut sections = BTreeMap::new();
    let mut problems = Vec::new();
    for s in &template.sections {
        if !ctx.applies(&s.applicability) || !s.fixed_kind() {
            continue;
        }
        let fixed = s.fixed.clone().unwrap_or_default();
        match s.kind {
            SectionKind::Literal => {
                sections.insert(s.id.clone(), fixed);
            }
            _ => match resolver.resolve(&fixed) {
                Some(content) => {
                    sections.insert(s.id.clone(), content);
                }
                None => problems.push(format!(
                    "reference {fixed:?} in section {:?} did not resolve",
                    s.id
                )),
            },
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut projection = Projection {
        id: projection_id.to_string(),
        revision: String::new(),
        template_id: template.id.clone(),
        template_revision: template.revision.clone(),
        lifecycle,
        sections,
    };
    projection.revision = revision_of(&projection, "assembled");
    Ok(ProjectionState {
        projection,
        incorporated: BTreeSet::new(),
        certificate: None,
    })
}

fn revision_of(p: &Projection, salt: &str) -> String {
    let body = serde_json::to_vec(&(&p.template_id, &p.template_revision, &p.sections, salt))
        .unwrap_or_default();
    sha256_hex(&body).chars().take(32).collect()
}

/// Markdown is one rendering of the structured fields: headings are written
/// from section ids and carry no meaning of their own.
pub fn render_markdown(template: &TemplateDef, projection: &Projection) -> String {
    let mut out = String::new();
    for s in &template.sections {
        if let Some(content) = projection.sections.get(&s.id) {
            out.push_str(&format!("## {}\n{}\n\n", s.id, content));
        }
    }
    out
}

// --- whole-document validation ----------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    TemplateMismatch {
        patch: (String, String),
        projection: (String, String),
    },
    BaseRevisionMismatch {
        patch: String,
        projection: String,
    },
    UnknownSection {
        section: String,
    },
    FixedSection {
        section: String,
    },
    Unauthorized {
        section: String,
        editor: String,
    },
    InputNotSelected {
        section: String,
        input: String,
    },
    NotApplicable {
        section: String,
    },
    Conflict {
        section: String,
        expected: Option<String>,
        actual: Option<String>,
    },
    DuplicateOperation {
        section: String,
    },
    RequiredRemoved {
        section: String,
    },
    RequiredMissing {
        section: String,
    },
    RuleFailed {
        section: String,
        rule: String,
    },
    OverBudget {
        section: String,
        limit: usize,
        actual: usize,
    },
    InvariantFailed {
        invariant: String,
    },
    PresentButNotApplicable {
        section: String,
    },
}

/// Check a projection as a whole against its template.
pub fn validate_document(
    template: &TemplateDef,
    projection: &Projection,
    ctx: &Context,
) -> Vec<Reason> {
    let mut reasons = Vec::new();
    for s in &template.sections {
        let applies = ctx.applies(&s.applicability);
        let content = projection.sections.get(&s.id);
        match (applies, content) {
            (false, Some(_)) => reasons.push(Reason::PresentButNotApplicable {
                section: s.id.clone(),
            }),
            (true, None) if s.required => reasons.push(Reason::RequiredMissing {
                section: s.id.clone(),
            }),
            (true, Some(c)) => {
                for r in &s.rules {
                    if !r.holds(c) {
                        reasons.push(Reason::RuleFailed {
                            section: s.id.clone(),
                            rule: r.name(),
                        });
                    }
                }
                if let Some(limit) = s.max_bytes {
                    if c.len() > limit {
                        reasons.push(Reason::OverBudget {
                            section: s.id.clone(),
                            limit,
                            actual: c.len(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    for id in projection.sections.keys() {
        if template.section(id).is_none() {
            reasons.push(Reason::UnknownSection {
                section: id.clone(),
            });
        }
    }
    for inv in &template.invariants {
        let present = |ids: &[String]| {
            ids.iter()
                .filter(|i| projection.sections.contains_key(*i))
                .count()
        };
        let ok = match inv {
            Invariant::MaxTotalBytes(n) => {
                projection.sections.values().map(String::len).sum::<usize>() <= *n
            }
            Invariant::AtLeastOneOf(ids) => present(ids) >= 1,
            Invariant::AllOrNone(ids) => matches!(present(ids), 0) || present(ids) == ids.len(),
        };
        if !ok {
            reasons.push(Reason::InvariantFailed {
                invariant: inv.name(),
            });
        }
    }
    reasons
}

// --- patches -----------------------------------------------------------

/// The schema version a serialized [`Patch`] carries in its one top-level
/// `schema_version` field. Reading any other version is refused by name.
pub const PATCH_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchOp {
    /// Add content to a section that is absent now.
    Add {
        section: String,
        content: String,
        inputs: Vec<String>,
    },
    /// Replace content whose digest is `base_digest`.
    Replace {
        section: String,
        content: String,
        base_digest: String,
        inputs: Vec<String>,
    },
    /// Remove content whose digest is `base_digest`.
    Remove {
        section: String,
        base_digest: String,
    },
}

impl PatchOp {
    fn section(&self) -> &str {
        match self {
            PatchOp::Add { section, .. }
            | PatchOp::Replace { section, .. }
            | PatchOp::Remove { section, .. } => section,
        }
    }
}

/// How exact the projection base must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasePolicy {
    /// The projection must still be at exactly the base revision.
    ExactRevision,
    /// The projection may have moved, provided every section the patch touches
    /// is still what the patch was based on. Edits elsewhere are preserved.
    TouchedSections,
}

/// A candidate edit. It serializes as one JSON object that adds a top-level
/// `schema_version` ([`PATCH_SCHEMA_VERSION`]) to these fields, so a worker with
/// no database can carry it to the server that applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "PatchWire", try_from = "PatchWire")]
pub struct Patch {
    pub template_id: String,
    pub template_revision: String,
    pub base_projection_revision: String,
    pub base_policy: BasePolicy,
    pub editor: String,
    pub ops: Vec<PatchOp>,
    /// The inputs this candidate claims to have incorporated.
    pub incorporates: BTreeSet<String>,
}

/// The serialized form of a [`Patch`]: its fields plus the schema version.
#[derive(Serialize, Deserialize)]
struct PatchWire {
    schema_version: u32,
    template_id: String,
    template_revision: String,
    base_projection_revision: String,
    base_policy: BasePolicy,
    editor: String,
    ops: Vec<PatchOp>,
    incorporates: BTreeSet<String>,
}

impl From<Patch> for PatchWire {
    fn from(p: Patch) -> Self {
        PatchWire {
            schema_version: PATCH_SCHEMA_VERSION,
            template_id: p.template_id,
            template_revision: p.template_revision,
            base_projection_revision: p.base_projection_revision,
            base_policy: p.base_policy,
            editor: p.editor,
            ops: p.ops,
            incorporates: p.incorporates,
        }
    }
}

impl TryFrom<PatchWire> for Patch {
    type Error = crate::schema::SchemaError;

    fn try_from(w: PatchWire) -> Result<Self, Self::Error> {
        if w.schema_version != PATCH_SCHEMA_VERSION {
            return Err(crate::schema::SchemaError::UnsupportedSchemaVersion {
                version: w.schema_version,
                supported: PATCH_SCHEMA_VERSION,
            });
        }
        Ok(Patch {
            template_id: w.template_id,
            template_revision: w.template_revision,
            base_projection_revision: w.base_projection_revision,
            base_policy: w.base_policy,
            editor: w.editor,
            ops: w.ops,
            incorporates: w.incorporates,
        })
    }
}

/// A candidate rejected as a whole, with every reason found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub reasons: Vec<Reason>,
}

/// Apply `patch` to `state`, or reject it entirely. `state` is never changed.
pub fn apply(
    template: &TemplateDef,
    state: &ProjectionState,
    patch: &Patch,
    ctx: &Context,
) -> Result<ProjectionState, Rejection> {
    let p = &state.projection;
    let mut reasons = Vec::new();
    if (patch.template_id.as_str(), patch.template_revision.as_str())
        != (template.id.as_str(), template.revision.as_str())
        || (p.template_id.as_str(), p.template_revision.as_str())
            != (template.id.as_str(), template.revision.as_str())
    {
        reasons.push(Reason::TemplateMismatch {
            patch: (patch.template_id.clone(), patch.template_revision.clone()),
            projection: (p.template_id.clone(), p.template_revision.clone()),
        });
    }
    if patch.base_policy == BasePolicy::ExactRevision
        && patch.base_projection_revision != p.revision
    {
        reasons.push(Reason::BaseRevisionMismatch {
            patch: patch.base_projection_revision.clone(),
            projection: p.revision.clone(),
        });
    }
    let mut touched = BTreeSet::new();
    let mut next = p.sections.clone();
    for op in &patch.ops {
        let id = op.section();
        if !touched.insert(id.to_string()) {
            reasons.push(Reason::DuplicateOperation {
                section: id.to_string(),
            });
            continue;
        }
        let Some(def) = template.section(id) else {
            reasons.push(Reason::UnknownSection {
                section: id.to_string(),
            });
            continue;
        };
        if def.fixed_kind() {
            reasons.push(Reason::FixedSection {
                section: id.to_string(),
            });
            continue;
        }
        if !def.editors.contains(&patch.editor) {
            reasons.push(Reason::Unauthorized {
                section: id.to_string(),
                editor: patch.editor.clone(),
            });
            continue;
        }
        if !ctx.applies(&def.applicability) {
            reasons.push(Reason::NotApplicable {
                section: id.to_string(),
            });
            continue;
        }
        let inputs: &[String] = match op {
            PatchOp::Add { inputs, .. } | PatchOp::Replace { inputs, .. } => inputs,
            PatchOp::Remove { .. } => &[],
        };
        if let Some(selector) = &def.input_selector {
            let admitted = ctx.selector_inputs.get(selector);
            for input in inputs {
                if !admitted.is_some_and(|a| a.contains(input)) {
                    reasons.push(Reason::InputNotSelected {
                        section: id.to_string(),
                        input: input.clone(),
                    });
                }
            }
        } else if !inputs.is_empty() {
            reasons.push(Reason::InputNotSelected {
                section: id.to_string(),
                input: inputs[0].clone(),
            });
        }
        let current = p.sections.get(id);
        match op {
            PatchOp::Add { content, .. } => {
                if let Some(actual) = current {
                    reasons.push(Reason::Conflict {
                        section: id.to_string(),
                        expected: None,
                        actual: Some(content_digest(actual)),
                    });
                } else {
                    next.insert(id.to_string(), content.clone());
                }
            }
            PatchOp::Replace {
                content,
                base_digest,
                ..
            } => match current {
                Some(actual) if &content_digest(actual) == base_digest => {
                    next.insert(id.to_string(), content.clone());
                }
                other => reasons.push(Reason::Conflict {
                    section: id.to_string(),
                    expected: Some(base_digest.clone()),
                    actual: other.map(|c| content_digest(c)),
                }),
            },
            PatchOp::Remove { base_digest, .. } => {
                if def.required && ctx.applies(&def.applicability) {
                    reasons.push(Reason::RequiredRemoved {
                        section: id.to_string(),
                    });
                    continue;
                }
                match current {
                    Some(actual) if &content_digest(actual) == base_digest => {
                        next.remove(id);
                    }
                    other => reasons.push(Reason::Conflict {
                        section: id.to_string(),
                        expected: Some(base_digest.clone()),
                        actual: other.map(|c| content_digest(c)),
                    }),
                }
            }
        }
    }
    if !reasons.is_empty() {
        return Err(Rejection { reasons });
    }
    let candidate = Projection {
        id: p.id.clone(),
        revision: String::new(),
        template_id: p.template_id.clone(),
        template_revision: p.template_revision.clone(),
        lifecycle: p.lifecycle,
        sections: next,
    };
    let invalid = validate_document(template, &candidate, ctx);
    if !invalid.is_empty() {
        return Err(Rejection { reasons: invalid });
    }
    let mut accepted = candidate;
    accepted.revision = revision_of(&accepted, &p.revision);
    let mut incorporated = state.incorporated.clone();
    incorporated.extend(patch.incorporates.iter().cloned());
    Ok(ProjectionState {
        projection: accepted,
        incorporated,
        certificate: state.certificate.clone(),
    })
}

// --- text diff -----------------------------------------------------------

/// One line of a replaced section's diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLine {
    /// The line is in both revisions.
    Same(String),
    /// The line is only in the later revision.
    Added(String),
    /// The line is only in the earlier revision.
    Removed(String),
}

/// How one section differs between two revisions of a projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionChange {
    /// The section's text is byte for byte the same, or it is absent from both.
    Unchanged,
    /// The section is only in the later revision. These are all its lines.
    Added { lines: Vec<String> },
    /// The section is only in the earlier revision. These are all its lines.
    Removed { lines: Vec<String> },
    /// The section is in both with different text: its line diff.
    Replaced { lines: Vec<DiffLine> },
}

/// One section of a [`KnowledgeDiff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionDiff {
    pub section: String,
    /// `literal` or `reference`: only trusted assembly writes it, so a patch
    /// never changes it.
    pub fixed: bool,
    pub change: SectionChange,
}

/// The text difference between two revisions of a projection, section by
/// section: the template's sections in template order, then any section the
/// template does not name, by id. Every section is listed, changed or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeDiff {
    pub sections: Vec<SectionDiff>,
}

impl KnowledgeDiff {
    /// Whether no section changed.
    pub fn is_empty(&self) -> bool {
        self.sections
            .iter()
            .all(|s| s.change == SectionChange::Unchanged)
    }

    /// The sections that changed, in order.
    pub fn changed(&self) -> impl Iterator<Item = &SectionDiff> {
        self.sections
            .iter()
            .filter(|s| s.change != SectionChange::Unchanged)
    }

    /// A unified-style text rendering of the changed sections for an approver:
    /// a `## <section> (<change>)` heading, then each line prefixed with `+`,
    /// `-` or a space. An empty diff renders as the empty string.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for s in self.changed() {
            let (label, lines): (&str, Vec<(char, &str)>) = match &s.change {
                SectionChange::Unchanged => continue,
                SectionChange::Added { lines } => {
                    ("added", lines.iter().map(|l| ('+', l.as_str())).collect())
                }
                SectionChange::Removed { lines } => {
                    ("removed", lines.iter().map(|l| ('-', l.as_str())).collect())
                }
                SectionChange::Replaced { lines } => (
                    "replaced",
                    lines
                        .iter()
                        .map(|l| match l {
                            DiffLine::Same(t) => (' ', t.as_str()),
                            DiffLine::Added(t) => ('+', t.as_str()),
                            DiffLine::Removed(t) => ('-', t.as_str()),
                        })
                        .collect(),
                ),
            };
            out.push_str(&format!("## {} ({label})\n", s.section));
            for (mark, line) in lines {
                out.push(mark);
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
        out
    }
}

fn text_lines(content: &str) -> Vec<String> {
    content.lines().map(str::to_string).collect()
}

/// The line diff of two texts, over their lines as [`str::lines`] splits
/// them, so a last line with or without a newline is the same line. The diff
/// algorithm is bought, not written (`similar`, Myers; "Buy versus build"
/// step 5, `ctl/docs/decisions.md`).
fn line_diff(before: &str, after: &str) -> Vec<DiffLine> {
    let before: Vec<&str> = before.lines().collect();
    let after: Vec<&str> = after.lines().collect();
    similar::TextDiff::configure()
        .diff_slices(&before, &after)
        .iter_all_changes()
        .map(|c| {
            let text = c.value().to_string();
            match c.tag() {
                similar::ChangeTag::Equal => DiffLine::Same(text),
                similar::ChangeTag::Insert => DiffLine::Added(text),
                similar::ChangeTag::Delete => DiffLine::Removed(text),
            }
        })
        .collect()
}

fn section_change(before: Option<&String>, after: Option<&String>) -> SectionChange {
    match (before, after) {
        (None, None) => SectionChange::Unchanged,
        (Some(b), Some(a)) if b == a => SectionChange::Unchanged,
        (None, Some(a)) => SectionChange::Added {
            lines: text_lines(a),
        },
        (Some(b), None) => SectionChange::Removed {
            lines: text_lines(b),
        },
        (Some(b), Some(a)) => SectionChange::Replaced {
            lines: line_diff(b, a),
        },
    }
}

/// The text difference between two revisions of a projection, section by
/// section. Fixed sections are compared like any other: trusted assembly
/// writes the same text into both, so they report as unchanged.
pub fn diff_projections(
    template: &TemplateDef,
    before: &Projection,
    after: &Projection,
) -> KnowledgeDiff {
    let mut sections = Vec::new();
    let mut seen = BTreeSet::new();
    for s in &template.sections {
        seen.insert(s.id.as_str());
        sections.push(SectionDiff {
            section: s.id.clone(),
            fixed: s.fixed_kind(),
            change: section_change(before.sections.get(&s.id), after.sections.get(&s.id)),
        });
    }
    let extra: BTreeSet<&str> = before
        .sections
        .keys()
        .chain(after.sections.keys())
        .map(String::as_str)
        .filter(|id| !seen.contains(id))
        .collect();
    for id in extra {
        sections.push(SectionDiff {
            section: id.to_string(),
            fixed: false,
            change: section_change(before.sections.get(id), after.sections.get(id)),
        });
    }
    KnowledgeDiff { sections }
}

/// What `patch` would change in `state`, as text: [`apply`] it, then
/// [`diff_projections`] the base against the result. A patch [`apply`] rejects
/// is rejected here the same way, with every reason, and has no diff.
pub fn diff_patch(
    template: &TemplateDef,
    state: &ProjectionState,
    patch: &Patch,
    ctx: &Context,
) -> Result<KnowledgeDiff, Rejection> {
    let next = apply(template, state, patch, ctx)?;
    Ok(diff_projections(
        template,
        &state.projection,
        &next.projection,
    ))
}

// --- lifecycles --------------------------------------------------------

#[derive(Debug)]
pub enum LifecycleError {
    /// An ephemeral projection is never retained.
    EphemeralNotRetained,
    /// A maintained projection has no refresh until its prerequisite exists.
    MaintainedRefreshDisabled {
        requires: &'static str,
    },
    NotPinned(ProjectionLifecycle),
    /// Only a maintained head is retained by `maintained::retain_maintained`.
    NotMaintained(ProjectionLifecycle),
    /// The record at a maintained head is a bare projection, as
    /// [`retain_pinned`] writes it: it carries no input evidence and no
    /// `covered_through`, so it is refused rather than read as an empty head.
    NoInputEvidence {
        id: String,
    },
    Store(StoreError),
    Corrupt(String),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LifecycleError::EphemeralNotRetained => {
                write!(f, "an ephemeral projection is not retained")
            }
            LifecycleError::MaintainedRefreshDisabled { requires } => {
                write!(f, "maintained refresh is disabled until {requires} exists")
            }
            LifecycleError::NotPinned(l) => {
                write!(f, "only a pinned projection is retained, not {l:?}")
            }
            LifecycleError::NotMaintained(l) => {
                write!(
                    f,
                    "only a maintained projection is retained as a head, not {l:?}"
                )
            }
            LifecycleError::NoInputEvidence { id } => write!(
                f,
                "projection {id} was retained without input evidence (a pinned record), \
                 not as a maintained head"
            ),
            LifecycleError::Store(e) => write!(f, "store: {e}"),
            LifecycleError::Corrupt(why) => write!(f, "retained projection is unreadable: {why}"),
        }
    }
}

impl std::error::Error for LifecycleError {}

impl From<StoreError> for LifecycleError {
    fn from(e: StoreError) -> Self {
        LifecycleError::Store(e)
    }
}

/// The qualification a maintained projection waits for.
pub const MAINTAINED_REFRESH_PREREQUISITE: &str = "ctx-maintained-projections";

/// Refreshing a maintained projection in the background. Disabled.
pub fn refresh_maintained(state: &ProjectionState) -> Result<ProjectionState, LifecycleError> {
    let _ = state;
    Err(LifecycleError::MaintainedRefreshDisabled {
        requires: MAINTAINED_REFRESH_PREREQUISITE,
    })
}

/// Retain a pinned projection in the namespace store as its next revision.
/// `expected_head` is the revision the caller last saw (`None`: none yet).
pub fn retain_pinned<S: ContextStore + ?Sized>(
    store: &S,
    state: &ProjectionState,
    expected_head: Option<&str>,
    principal: &str,
) -> Result<u64, LifecycleError> {
    match state.projection.lifecycle {
        ProjectionLifecycle::Pinned => {}
        ProjectionLifecycle::Ephemeral => return Err(LifecycleError::EphemeralNotRetained),
        other => return Err(LifecycleError::NotPinned(other)),
    }
    let body =
        serde_json::to_vec_pretty(state).map_err(|e| LifecycleError::Corrupt(e.to_string()))?;
    let path = ObjectPath::revision(
        "projections",
        &state.projection.id,
        &state.projection.revision,
    )?;
    let key = path.head_key();
    let ack = store.commit_object(
        path,
        &body,
        CommitRequest {
            principal: principal.to_string(),
            request_digest: sha256_hex(&body),
            expected_heads: BTreeMap::from([(key, expected_head.map(String::from))]),
            events: vec![serde_json::json!({
                "kind": "projection-pinned",
                "projection": state.projection.id,
                "revision": state.projection.revision,
            })],
            ..CommitRequest::default()
        },
    )?;
    Ok(ack.commit_seq)
}

/// The retained pinned projection with id `id`, at its current head.
pub fn load_pinned<S: ContextStore + ?Sized>(
    store: &S,
    id: &str,
) -> Result<Option<ProjectionState>, LifecycleError> {
    let Some(revision) = store.head(&format!("projections/{id}"))? else {
        return Ok(None);
    };
    let path = ObjectPath::revision("projections", id, &revision)?;
    match store.read_object(&path)? {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| LifecycleError::Corrupt(e.to_string())),
        None => Ok(None),
    }
}

// --- migration ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationStep {
    Rename {
        from: String,
        to: String,
    },
    /// Drop a section. Dropping curated or generated content needs the loss
    /// acknowledged.
    Drop {
        section: String,
        acknowledge_loss: bool,
    },
    /// Content for a section the new template requires and cannot assemble.
    Supply {
        section: String,
        content: String,
    },
}

#[derive(Debug, Clone)]
pub struct Migration {
    pub from: (String, String),
    pub to: (String, String),
    pub steps: Vec<MigrationStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationReason {
    NotFromThisTemplate,
    NotToThisTemplate,
    TemplateInvalid(Vec<String>),
    /// Content with no home in the new template and no step saying what to do.
    Unaccounted {
        section: String,
    },
    /// Dropping this content would lose editor work and was not acknowledged.
    LossNotAcknowledged {
        section: String,
    },
    /// A section would change kind, and with it who may write it.
    KindChanged {
        section: String,
        from: SectionKind,
        to: SectionKind,
    },
    UnknownStepTarget {
        section: String,
    },
    ReferenceUnresolved {
        section: String,
    },
    Document(Vec<Reason>),
}

/// Move a projection to another template revision by an explicit, checked
/// migration. Curated content is carried over byte for byte. Anything the
/// migration does not account for refuses it; the original state is untouched.
pub fn migrate(
    old: &TemplateDef,
    new: &TemplateDef,
    state: &ProjectionState,
    migration: &Migration,
    resolver: &dyn ReferenceResolver,
    ctx: &Context,
) -> Result<ProjectionState, Vec<MigrationReason>> {
    let mut reasons = Vec::new();
    let p = &state.projection;
    if migration.from != (old.id.clone(), old.revision.clone())
        || (p.template_id.as_str(), p.template_revision.as_str())
            != (old.id.as_str(), old.revision.as_str())
    {
        reasons.push(MigrationReason::NotFromThisTemplate);
    }
    if migration.to != (new.id.clone(), new.revision.clone()) {
        reasons.push(MigrationReason::NotToThisTemplate);
    }
    if let Err(problems) = new.check() {
        reasons.push(MigrationReason::TemplateInvalid(problems));
    }
    if !reasons.is_empty() {
        return Err(reasons);
    }
    let mut renames: BTreeMap<&str, &str> = BTreeMap::new();
    let mut drops: BTreeMap<&str, bool> = BTreeMap::new();
    let mut supplied: BTreeMap<&str, &str> = BTreeMap::new();
    for step in &migration.steps {
        match step {
            MigrationStep::Rename { from, to } => {
                if old.section(from).is_none() {
                    reasons.push(MigrationReason::UnknownStepTarget {
                        section: from.clone(),
                    });
                }
                if new.section(to).is_none() {
                    reasons.push(MigrationReason::UnknownStepTarget {
                        section: to.clone(),
                    });
                }
                renames.insert(from, to);
            }
            MigrationStep::Drop {
                section,
                acknowledge_loss,
            } => {
                if old.section(section).is_none() {
                    reasons.push(MigrationReason::UnknownStepTarget {
                        section: section.clone(),
                    });
                }
                drops.insert(section, *acknowledge_loss);
            }
            MigrationStep::Supply { section, content } => {
                if new.section(section).is_none() {
                    reasons.push(MigrationReason::UnknownStepTarget {
                        section: section.clone(),
                    });
                }
                supplied.insert(section, content);
            }
        }
    }
    let mut sections = BTreeMap::new();
    for (id, content) in &p.sections {
        let Some(old_def) = old.section(id) else {
            reasons.push(MigrationReason::Unaccounted {
                section: id.clone(),
            });
            continue;
        };
        if let Some(acknowledged) = drops.get(id.as_str()) {
            if !old_def.fixed_kind() && !acknowledged {
                reasons.push(MigrationReason::LossNotAcknowledged {
                    section: id.clone(),
                });
            }
            continue;
        }
        let target = renames.get(id.as_str()).copied().unwrap_or(id.as_str());
        let Some(new_def) = new.section(target) else {
            reasons.push(MigrationReason::Unaccounted {
                section: id.clone(),
            });
            continue;
        };
        if new_def.kind != old_def.kind {
            reasons.push(MigrationReason::KindChanged {
                section: id.clone(),
                from: old_def.kind,
                to: new_def.kind,
            });
            continue;
        }
        if new_def.fixed_kind() {
            // Trusted content is reassembled from the new template, not copied.
            continue;
        }
        sections.insert(target.to_string(), content.clone());
    }
    for def in &new.sections {
        if !ctx.applies(&def.applicability) {
            continue;
        }
        if def.fixed_kind() {
            let fixed = def.fixed.clone().unwrap_or_default();
            match def.kind {
                SectionKind::Literal => {
                    sections.insert(def.id.clone(), fixed);
                }
                _ => match resolver.resolve(&fixed) {
                    Some(c) => {
                        sections.insert(def.id.clone(), c);
                    }
                    None => reasons.push(MigrationReason::ReferenceUnresolved {
                        section: def.id.clone(),
                    }),
                },
            }
        } else if let Some(content) = supplied.get(def.id.as_str()) {
            sections.insert(def.id.clone(), content.to_string());
        }
    }
    if !reasons.is_empty() {
        return Err(reasons);
    }
    let mut migrated = Projection {
        id: p.id.clone(),
        revision: String::new(),
        template_id: new.id.clone(),
        template_revision: new.revision.clone(),
        lifecycle: p.lifecycle,
        sections,
    };
    let invalid = validate_document(new, &migrated, ctx);
    if !invalid.is_empty() {
        return Err(vec![MigrationReason::Document(invalid)]);
    }
    migrated.revision = revision_of(&migrated, &p.revision);
    Ok(ProjectionState {
        projection: migrated,
        incorporated: state.incorporated.clone(),
        certificate: state.certificate.clone(),
    })
}
