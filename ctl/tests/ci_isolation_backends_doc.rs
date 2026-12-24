//! `ci-fastenv-backend-scout`: the fastenv backend survey exists, carries the
//! sections a reader needs to act on it, and is linked from the isolation
//! design note. Read through `CARGO_MANIFEST_DIR`, never a cwd-relative path.

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel),
    )
    .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

#[test]
fn survey_has_every_required_section() {
    let doc = read("docs/technical/ci-isolation-backends.md");
    for heading in [
        "## Measurement",
        "## Recommendation",
        "## Open questions",
        "## Candidate features",
    ] {
        assert!(
            doc.lines().any(|l| l.trim_end() == heading),
            "docs/technical/ci-isolation-backends.md lacks the section `{heading}`"
        );
    }
}

#[test]
fn survey_cites_sources_on_both_sides() {
    let doc = read("docs/technical/ci-isolation-backends.md");
    for cite in [
        "crates/sandbox/src/lib.rs:497",
        "crates/core/src/cache.rs:594",
        "src/fork.rs:108",
        "src/discard.rs",
        "exec.rs:530",
    ] {
        assert!(doc.contains(cite), "survey no longer cites `{cite}`");
    }
}

#[test]
fn survey_is_linked_from_universal_isolation() {
    let design = read("docs/technical/universal-isolation.md");
    assert!(
        design.contains("ci-isolation-backends.md"),
        "universal-isolation.md does not point at the backend survey"
    );
}
