//! A publishable melt crate must give every sibling path dependency a version. Without one, cargo-deny's
//! `wildcards = "deny"` fails in any app that depends on the crate, and allow-wildcard-paths does not help
//! because melt crates count as public.

use std::fs;
use std::path::Path;

/// Dependency lines under any `[...dependencies]` table that name a path and no version.
fn versionless_path_deps(manifest: &str) -> Vec<String> {
    let mut in_deps = false;
    let mut found = Vec::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_deps = line
                .trim_matches(|c| c == '[' || c == ']')
                .ends_with("dependencies");
        } else if in_deps && line.contains("path =") && !line.contains("version") {
            found.push(line.to_string());
        }
    }
    found
}

fn publishable(manifest: &str) -> bool {
    !manifest
        .lines()
        .any(|l| l.replace(' ', "") == "publish=false")
}

#[test]
fn publishable_crates_version_their_path_dependencies() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut bad = Vec::new();
    for entry in fs::read_dir(crates).unwrap() {
        let manifest_path = entry.unwrap().path().join("Cargo.toml");
        let Ok(text) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        if publishable(&text) {
            for dep in versionless_path_deps(&text) {
                bad.push(format!("{}: {dep}", manifest_path.display()));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "path dependencies without a version:\n{}",
        bad.join("\n")
    );
}

#[test]
fn the_lint_sees_a_versionless_path_dependency() {
    let manifest = "[dependencies]\nmelt-core = { path = \"../melt-core\" }\nserde = \"1\"\n";
    assert_eq!(versionless_path_deps(manifest).len(), 1);
    let fixed = "[dependencies]\nmelt-core = { version = \"0.1.0\", path = \"../melt-core\" }\n";
    assert!(versionless_path_deps(fixed).is_empty());
    assert!(!publishable("[package]\npublish = false\n"));
}
