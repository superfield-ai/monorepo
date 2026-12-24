//! The driver, its ports and its file log name no `forge_core` item (finding F8:
//! the driver took a whole database). This reads the three sources and fails on
//! any `forge_core` path.

use std::path::Path;

/// Every line of `text` that names `forge_core` (or the `forge-core` crate).
fn forge_core_violations(text: &str) -> Vec<String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| line.contains("forge_core") || line.contains("forge-core"))
        .map(|(number, line)| format!("line {}: {}", number + 1, line.trim()))
        .collect()
}

#[test]
fn the_driver_ports_and_file_log_name_no_forge_core_path() {
    let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
    for file in ["driver.rs", "ports.rs", "file_log.rs"] {
        let text = std::fs::read_to_string(src.join(file)).unwrap();
        let found = forge_core_violations(&text);
        assert!(
            found.is_empty(),
            "{file} names forge_core:\n{}",
            found.join("\n")
        );
    }
}

#[test]
fn the_checker_reports_a_fixture_that_names_forge_core_database() {
    let fixture = "use std::path::Path;\npub fn run(db: &mut forge_core::Database) {}\n";
    let found = forge_core_violations(fixture);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("forge_core::Database"));
    assert!(forge_core_violations("use forge_flow_model::reduce::reduce;").is_empty());
}
