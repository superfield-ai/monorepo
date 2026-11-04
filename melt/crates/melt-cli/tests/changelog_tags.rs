//! Drift between melt release tags and `melt/CHANGELOG.md`. Every git tag matching `melt/v*` has a `## <tag>` section,
//! and every section names a tag that exists. A missing git or a checkout that cannot list tags fails, never passes.

use std::path::{Path, PathBuf};
use std::process::Command;

fn melt_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn tags() -> Vec<String> {
    let out = Command::new("git")
        .current_dir(melt_root())
        .args(["tag", "-l", "melt/v*"])
        .output()
        .expect("git is required to list melt release tags");
    assert!(
        out.status.success(),
        "git tag -l failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// The `## melt/v...` sections of a changelog: tag name and body.
fn sections(changelog: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in changelog.lines() {
        if let Some(head) = line.strip_prefix("## ") {
            out.push((head.trim().to_string(), String::new()));
        } else if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    out.retain(|(h, _)| h.starts_with("melt/v"));
    out
}

/// Every problem between the tag list and the changelog. Empty when they agree.
fn drift(tags: &[String], changelog: &str) -> Vec<String> {
    let secs = sections(changelog);
    let mut problems = Vec::new();
    for t in tags {
        if !secs.iter().any(|(h, _)| h == t) {
            problems.push(format!("tag {t} has no section in melt/CHANGELOG.md"));
        }
    }
    for (h, _) in &secs {
        if !tags.contains(h) {
            problems.push(format!("section {h} names a tag that does not exist"));
        }
    }
    problems
}

fn changelog() -> String {
    std::fs::read_to_string(melt_root().join("CHANGELOG.md")).expect("melt/CHANGELOG.md must exist")
}

#[test]
fn every_melt_tag_has_a_changelog_section_and_every_section_a_tag() {
    let tags = tags();
    assert!(
        !tags.is_empty(),
        "no melt/v* tag is visible; fetch tags before running this test"
    );
    let problems = drift(&tags, &changelog());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The first tag was cut by hand without the sandboxed gate. Its section says so.
#[test]
fn the_hand_cut_tag_names_its_advisory_evidence_tier() {
    let secs = sections(&changelog());
    let (_, body) = secs
        .iter()
        .find(|(h, _)| h == "melt/v2026.11.03")
        .expect("melt/CHANGELOG.md has no section for melt/v2026.11.03");
    assert!(body.contains("Evidence tier: advisory"), "{body}");
    assert!(body.contains("hand-cut"), "{body}");
}

/// Defeat: a tag with no section, and a section with no tag, are both reported.
#[test]
fn drift_reports_a_missing_section_and_an_unknown_tag() {
    let log = changelog();
    let without = log.replace("## melt/v2026.11.03", "## removed");
    let tags = vec!["melt/v2026.11.03".to_string()];
    assert!(drift(&tags, &without)
        .iter()
        .any(|p| p.contains("tag melt/v2026.11.03 has no section")));
    assert!(drift(&[], &log)
        .iter()
        .any(|p| p.contains("section melt/v2026.11.03")));
}
