//! Structure checks on Melt's canonical documents. The melt-inference vendor ruling under plan rule 2 must stay in
//! `docs/decisions.md` with every item the ruling records, and the Grounding and spend section must stay in both
//! `docs/decisions.md` and `docs/design/inference.md`, with its three headings and the restart-gap sentence.
//!
//! The documents are read at run time, not embedded, and each check is also run on a copy with one item removed,
//! so a check that cannot fail fails here.

use std::fs;
use std::path::PathBuf;

const RULING_HEADING: &str =
    "## 2026-11-04: melt-inference keeps a provider-neutral seam and imports rig-core provisionally (plan rule 2)";
const GROUNDING_HEADING_DECISIONS: &str = "## 2026-11-04: melt-inference grounding and spend";
const GROUNDING_HEADING_DESIGN: &str = "## Grounding and spend";
const SUBHEADINGS: [&str; 3] = [
    "### Quote grounding",
    "### Citations and structured output are separate modes",
    "### Spend reservation lifecycle",
];
const RESTART_GAP: &str =
    "Without a durable ledger, a process that restarts and does not adopt its batch handles can pass the cap.";

/// What the ruling entry must say: the owner's decision and date, the option, and for option D the crate, its exact
/// version, the exception, and the review trigger, plus the evaluation order.
const RULING_ITEMS: [&str; 7] = [
    "Status: owner decision, 4 November 2026",
    "Chosen: option D",
    "The crate is `rig-core`",
    "pinned exactly at `=0.46.0`",
    "owner-directed provisional exception to the vendor-SDK refusal in the buy-versus-build procedure",
    "Review trigger: a second consumer adopts melt-inference, or the crate fails the Provider conformance suite, whichever comes first",
    "rig-core and similar multi-vendor Rust libraries were investigated first, before building a thin layer or choosing an Anthropic-specific crate",
];

/// The four facts the rig-core line states.
const RIG_FACTS: [&str; 4] = [
    "version tried: 0.46.0",
    "reqwest off and melt-http transport: yes",
    "Anthropic coverage: Messages yes, Message Batches no, document blocks yes, structured output yes",
    "outcome: adopted",
];

fn docs() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../docs")
}

/// The section that starts at the line `heading`, up to the next `## ` heading.
fn section<'a>(doc: &'a str, heading: &str) -> Option<&'a str> {
    let marker = format!("\n{heading}\n");
    let from = doc.find(&marker)? + 1;
    let rest = &doc[from + heading.len()..];
    let len = rest.find("\n## ").map_or(rest.len(), |i| i + 1);
    Some(&doc[from..from + heading.len() + len])
}

fn ruling_problems(decisions: &str) -> Vec<String> {
    let Some(body) = section(decisions, RULING_HEADING) else {
        return vec![format!("decisions.md has no entry {RULING_HEADING:?}")];
    };
    let mut out: Vec<String> = RULING_ITEMS
        .iter()
        .filter(|item| !body.contains(*item))
        .map(|item| format!("the ruling entry does not say {item:?}"))
        .collect();
    match body.lines().find(|l| l.starts_with("rig-core:")) {
        None => out.push("the ruling entry has no `rig-core:` line".into()),
        Some(line) => out.extend(
            RIG_FACTS
                .iter()
                .filter(|f| !line.contains(*f))
                .map(|f| format!("the rig-core line does not state {f:?}")),
        ),
    }
    out
}

fn grounding_problems(doc_name: &str, doc: &str, heading: &str) -> Vec<String> {
    let Some(body) = section(doc, heading) else {
        return vec![format!("{doc_name} has no section {heading:?}")];
    };
    let mut out: Vec<String> = SUBHEADINGS
        .iter()
        .filter(|h| !body.lines().any(|l| l == **h))
        .map(|h| format!("{doc_name}: the Grounding and spend section has no heading {h:?}"))
        .collect();
    if !body.contains(RESTART_GAP) {
        out.push(format!(
            "{doc_name}: the Grounding and spend section lacks the restart-gap sentence"
        ));
    }
    out
}

fn read(rel: &str) -> String {
    fs::read_to_string(docs().join(rel)).unwrap_or_else(|e| panic!("read docs/{rel}: {e}"))
}

#[test]
fn the_vendor_ruling_is_recorded_with_every_item() {
    let problems = ruling_problems(&read("decisions.md"));
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn grounding_and_spend_is_in_both_documents() {
    let mut problems = grounding_problems(
        "decisions.md",
        &read("decisions.md"),
        GROUNDING_HEADING_DECISIONS,
    );
    problems.extend(grounding_problems(
        "design/inference.md",
        &read("design/inference.md"),
        GROUNDING_HEADING_DESIGN,
    ));
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn each_check_fails_when_its_item_is_removed() {
    let decisions = read("decisions.md");
    let design = read("design/inference.md");
    assert!(!ruling_problems(&decisions.replace(RULING_HEADING, "## gone")).is_empty());
    for item in RULING_ITEMS {
        assert!(
            !ruling_problems(&decisions.replace(item, "")).is_empty(),
            "removing {item:?} went unnoticed"
        );
    }
    for fact in RIG_FACTS {
        assert!(
            !ruling_problems(&decisions.replace(fact, "")).is_empty(),
            "removing {fact:?} went unnoticed"
        );
    }
    for (name, doc, heading) in [
        ("decisions.md", &decisions, GROUNDING_HEADING_DECISIONS),
        ("design/inference.md", &design, GROUNDING_HEADING_DESIGN),
    ] {
        assert!(!grounding_problems(name, &doc.replace(heading, "## gone"), heading).is_empty());
        assert!(!grounding_problems(name, &doc.replace(RESTART_GAP, ""), heading).is_empty());
        for h in SUBHEADINGS {
            assert!(
                !grounding_problems(name, &doc.replace(h, "### gone"), heading).is_empty(),
                "{name}: removing {h:?} went unnoticed"
            );
        }
    }
}
