//! `guard-defeat-table`: every "Prevented" line of `docs/technical/daemon.md`
//! §2 and every row of the confinement table in `docs/architecture.md` names
//! the tests that defeat its guard, as `<file>::<test fn>`. These tests refuse
//! an id whose file is missing or holds no such test, so renaming or deleting
//! a named test turns this red. Read through `CARGO_MANIFEST_DIR`.

use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel),
    )
    .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

/// The lines after the first line `start` matches, up to the first line
/// `stop` matches.
fn section<'a>(doc: &'a str, start: &str, stop: fn(&str) -> bool) -> Vec<&'a str> {
    let lines: Vec<&str> = doc.lines().collect();
    let from = lines
        .iter()
        .position(|l| l.trim_end() == start)
        .unwrap_or_else(|| panic!("no line `{start}`"));
    lines[from + 1..]
        .iter()
        .take_while(|l| !stop(l))
        .copied()
        .collect()
}

/// Every backticked `<file>.rs::<name>` in `text`.
fn test_ids(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| {
            span.split_once(".rs::").is_some_and(|(file, name)| {
                !file.is_empty()
                    && !name.is_empty()
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
        .map(str::to_string)
        .collect()
}

/// `Err` naming why `id` is not a test: no such file, no `fn <name>(`, or a
/// function with no `#[test]`-style attribute above it.
fn resolve(id: &str) -> Result<(), String> {
    let (file, name) = id.split_once("::").unwrap();
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(file);
    let source = std::fs::read_to_string(&path).map_err(|e| format!("{id}: {file}: {e}"))?;
    let lines: Vec<&str> = source.lines().collect();
    let wanted = format!("fn {name}(");
    let at = lines
        .iter()
        .position(|l| {
            let l = l.trim_start();
            l.starts_with(&wanted) || l.contains(&format!(" {wanted}"))
        })
        .ok_or_else(|| format!("{id}: {file} has no `{wanted}`"))?;
    let is_test = lines[..at]
        .iter()
        .rev()
        .map(|l| l.trim())
        .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
        .any(|l| l.starts_with("#[") && l.contains("test"));
    if is_test {
        Ok(())
    } else {
        Err(format!("{id}: `{wanted}` in {file} is not a test"))
    }
}

fn assert_all_resolve(ids: &[String]) {
    let broken: Vec<String> = ids.iter().filter_map(|id| resolve(id).err()).collect();
    assert!(
        broken.is_empty(),
        "named tests that do not exist:\n{}",
        broken.join("\n")
    );
}

/// The data rows of the first markdown table in `lines`.
fn table_rows<'a>(lines: &[&'a str]) -> Vec<Vec<&'a str>> {
    lines
        .iter()
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .skip(2)
        .map(|l| {
            l.trim()
                .trim_matches('|')
                .split(" | ")
                .map(str::trim)
                .collect()
        })
        .collect()
}

fn daemon_section_2() -> String {
    let doc = read("docs/technical/daemon.md");
    section(&doc, "## 2. Boundary claims, stated precisely", |l| {
        l.starts_with("## ")
    })
    .join("\n")
}

#[test]
fn every_prevented_line_has_a_row_naming_at_least_one_test() {
    let text = daemon_section_2();
    let lines: Vec<&str> = text.lines().collect();
    let prevented: Vec<&str> = section(
        &text,
        "**Prevented** (the agent's uid cannot do these at all):",
        |l| l.starts_with("**"),
    )
    .into_iter()
    .filter(|l| l.starts_with("- "))
    .collect();
    let rows = table_rows(&lines);
    assert_eq!(
        rows.len(),
        prevented.len(),
        "daemon.md §2 has {} Prevented lines and {} table rows",
        prevented.len(),
        rows.len()
    );
    for row in &rows {
        assert_eq!(row.len(), 4, "{row:?}");
        assert!(!test_ids(row[2]).is_empty(), "row names no test: {row:?}");
        assert_eq!(row[3], "protected only", "{row:?}");
    }
}

#[test]
fn every_test_daemon_section_2_names_exists() {
    let ids = test_ids(&daemon_section_2());
    assert!(ids.len() >= 6, "{ids:?}");
    assert_all_resolve(&ids);
}

fn confinement_section() -> String {
    let doc = read("docs/architecture.md");
    section(&doc, "### What is confined, and what is not", |l| {
        l.starts_with("### ") || l.starts_with("## ")
    })
    .join("\n")
}

#[test]
fn every_confinement_row_names_a_test_or_says_it_has_no_guard() {
    let text = confinement_section();
    let lines: Vec<&str> = text.lines().collect();
    let rows = table_rows(&lines);
    assert!(rows.len() >= 5, "{rows:?}");
    for row in &rows {
        assert_eq!(row.len(), 6, "{row:?}");
        let cell = row[5];
        assert!(
            !test_ids(cell).is_empty() || cell.starts_with("No guard:"),
            "row names no test and gives no reason: {row:?}"
        );
    }
}

#[test]
fn every_test_the_confinement_table_names_exists() {
    let ids = test_ids(&confinement_section());
    assert!(ids.len() >= 5, "{ids:?}");
    assert_all_resolve(&ids);
}

/// The defeat run, kept: a renamed test no longer resolves.
#[test]
fn a_renamed_test_does_not_resolve() {
    let real = "crates/flowd/src/ledger.rs::the_ledger_file_is_created_mode_0600";
    assert_eq!(resolve(real), Ok(()));
    let renamed = "crates/flowd/src/ledger.rs::the_ledger_file_is_created_mode_0644";
    assert!(resolve(renamed).unwrap_err().contains("has no `fn"));
    let helper = "crates/flowd/src/ledger.rs::append";
    assert!(resolve(helper).unwrap_err().contains("is not a test"));
}
