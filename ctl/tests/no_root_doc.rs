//! `no-root-assumptions`: the isolation design note states the never-root
//! rule and the private-HOME rule, and names every site on the allowlist that
//! `tests/no_root.rs` enforces. Read through `CARGO_MANIFEST_DIR`.

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel),
    )
    .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

/// The lines under `## Never root`, up to the next level-two heading.
fn never_root_section(doc: &str) -> String {
    let lines: Vec<&str> = doc.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_end() == "## Never root")
        .expect("docs/technical/universal-isolation.md lacks the section `## Never root`");
    lines[start + 1..]
        .iter()
        .take_while(|l| !l.starts_with("## "))
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn never_root_states_the_private_home_rule() {
    let section = never_root_section(&read("docs/technical/universal-isolation.md"));
    assert!(section.contains("/home/forge-login"), "{section}");
    assert!(section.contains("mode=0700"), "{section}");
    assert!(section.contains("owned by the uid"), "{section}");
}

#[test]
fn never_root_names_every_allowlisted_site_and_the_allowlist_file() {
    let section = never_root_section(&read("docs/technical/universal-isolation.md"));
    assert!(section.contains("tests/no_root_allowlist.tsv"), "{section}");
    for row in read("tests/no_root_allowlist.tsv")
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
    {
        let file = row.split('\t').next().unwrap();
        assert!(
            section.contains(file),
            "the Never root section does not name the allowlisted site {file}"
        );
    }
}
