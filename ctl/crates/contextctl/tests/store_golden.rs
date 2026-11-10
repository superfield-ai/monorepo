//! A golden for the file-backed store (`contextctl-store-port`): the on-disk
//! output of one fixed scenario is byte-identical before and after the store
//! became a port. `GOLDEN` was recorded on the parent commit, before any code
//! changed, and moves only when the on-disk format is meant to change.
//!
//! What is left out of the dump, and why: `store.lock` and `purge.salt` (the
//! salt is random per store), and in each journal record the `transaction_id`
//! (it carries the process id) and `prev` (the chain digest of records that
//! carry that id). Every other byte under the namespace root is compared.

use contextctl::freshness::pin;
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::{CommitRequest, IdempotencyKey, NamespaceStore, ObjectPath};
use contextctl::template::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// sha256 of the dump below, recorded on the parent commit.
const GOLDEN: &str = "d417d1cd2763a4ad29db20bf796f1de3750ce5284077c863577cb2aa3b0374a8";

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

fn template() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal, true);
    title.fixed = Some("Feature dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = ["generator".to_string()].into();
    summary.rules = vec![Rule::NonEmpty];
    TemplateDef {
        id: "dossier".into(),
        revision: "t1".into(),
        sections: vec![title, summary],
        invariants: vec![],
    }
}

fn ctx() -> Context {
    Context {
        attributes: BTreeMap::new(),
        inputs_present: BTreeSet::new(),
        selector_inputs: BTreeMap::new(),
    }
}

fn first_revision() -> ProjectionState {
    let draft = assemble(
        &template(),
        "dossier",
        ProjectionLifecycle::Pinned,
        &|_: &str| None::<String>,
        &ctx(),
    )
    .unwrap();
    let patch = Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: draft.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "generator".into(),
        ops: vec![PatchOp::Add {
            section: "summary".into(),
            content: "Sources: src-1.".into(),
            inputs: vec![],
        }],
        incorporates: BTreeSet::new(),
    };
    apply(&template(), &draft, &patch, &ctx()).unwrap()
}

fn second_revision(base: &ProjectionState) -> ProjectionState {
    let patch = Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: base.projection.revision.clone(),
        base_policy: BasePolicy::TouchedSections,
        editor: "generator".into(),
        ops: vec![PatchOp::Replace {
            section: "summary".into(),
            content: "Sources: src-1, src-2.".into(),
            base_digest: content_digest(base.projection.sections.get("summary").unwrap()),
            inputs: vec![],
        }],
        incorporates: BTreeSet::new(),
    };
    apply(&template(), base, &patch, &ctx()).unwrap()
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        if path.is_dir() {
            walk(root, &path, out);
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .to_string();
        if rel == "store.lock" || rel == "purge.salt" {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let body = if rel.starts_with("events/commits/") {
            String::from_utf8(bytes)
                .unwrap()
                .lines()
                .map(normalise_journal_line)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            String::from_utf8_lossy(&bytes).to_string()
        };
        out.push(format!("== {rel}\n{body}\n"));
    }
}

fn normalise_journal_line(line: &str) -> String {
    let mut v: Value = serde_json::from_str(line).unwrap();
    let record = v.get_mut("record").unwrap();
    if let Value::String(s) = record {
        *record = serde_json::from_str(s).unwrap();
    }
    let obj = record.as_object_mut().unwrap();
    obj.remove("transaction_id");
    obj.remove("prev");
    serde_json::to_string(record).unwrap()
}

fn dump(root: &Path) -> String {
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.concat()
}

#[test]
fn the_file_store_writes_the_same_bytes_as_before_it_became_a_port() {
    let dir = std::env::temp_dir().join(format!("contextctl-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ns = NamespaceId::new("golden").unwrap();
    let store = NamespaceStore::open(&dir, &ns).unwrap();

    let one = first_revision();
    retain_pinned(&store, &one, None, "alice").unwrap();
    let two = second_revision(&one);
    retain_pinned(&store, &two, Some(&one.projection.revision), "alice").unwrap();
    // A stale head is refused and writes nothing.
    assert!(retain_pinned(&store, &two, Some("stale"), "alice").is_err());

    // A keyed commit, then its replay.
    let epoch = store.issue_epoch();
    let mut tx = store.begin().unwrap();
    let path = ObjectPath::revision("projections", "other", "r1").unwrap();
    store.stage_object(&mut tx, path, b"{\"k\":1}").unwrap();
    let request = CommitRequest {
        principal: "bob".into(),
        idempotency: Some(IdempotencyKey {
            epoch,
            key: "k-1".into(),
        }),
        request_digest: "d-1".into(),
        expected_heads: BTreeMap::from([("projections/other".to_string(), None)]),
        events: vec![serde_json::json!({"kind": "golden"})],
        result: serde_json::json!({"ok": true}),
        ..CommitRequest::default()
    };
    store.commit(tx, request).unwrap();

    let snapshot = pin(&store, None).unwrap();
    assert_eq!(snapshot.current_at(), 3);
    assert!(load_pinned(&store, "dossier").unwrap().is_some());

    let text = dump(&dir.join("golden"));
    let digest = contextctl::sha256_hex(text.as_bytes());
    if digest != GOLDEN {
        eprintln!("{text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(digest, GOLDEN, "the dump above is what changed");
}
