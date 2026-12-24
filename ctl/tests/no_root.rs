//! `no-root-assumptions`: nothing in this workspace assumes root.
//!
//! An operation is bound to the caller's own uid, and anything that truly
//! needs a privilege says so by name and refuses without it. This file walks
//! the production sources and refuses a literal root assumption that is not
//! on the allowlist (`tests/no_root_allowlist.tsv`). The allowlist names each
//! remaining site and the reason it is legitimate, and an entry that no
//! longer matches a site fails too, so the list cannot go stale.
//!
//! Test code is exempt: a `#[cfg(test)]` item, a `tests.rs` or `*_tests.rs`
//! file, and anything under a `tests/` directory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const ALLOWLIST: &str = "tests/no_root_allowlist.tsv";

/// A line that assumes or requires root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rule {
    /// A comparison of a uid (`uid`, `euid`, `uid()`, `geteuid()`) with `0`.
    UidZeroCheck,
    /// A root owner by name: `root:root`, or `uid_of("root")` and friends.
    RootOwnerExpectation,
    /// A fixed path under `/usr/local/bin`, which is an install location.
    UsrLocalBinPath,
    /// A `chown` whose target is uid or gid 0.
    ChownToRoot,
    /// A shell test of a uid against `0`, or a `find -user 0`.
    ShellUidZero,
}

impl Rule {
    fn name(self) -> &'static str {
        match self {
            Rule::UidZeroCheck => "uid-zero-check",
            Rule::RootOwnerExpectation => "root-owner-expectation",
            Rule::UsrLocalBinPath => "usr-local-bin-path",
            Rule::ChownToRoot => "chown-to-root",
            Rule::ShellUidZero => "shell-uid-zero",
        }
    }
}

/// One line that matched a rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    file: String,
    line: usize,
    rule: Rule,
    text: String,
}

/// Whether `code` compares a uid (or euid, or `geteuid()`) with `0`, on
/// either side of the operator. Whitespace is ignored, so `uid == 0`,
/// `uid()==0` and `0 != euid` all match.
fn compares_uid_with_zero(code: &str) -> bool {
    let squashed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    for op in ["==", "!="] {
        for (at, _) in squashed.match_indices(op) {
            let before = &squashed[..at];
            let after = &squashed[at + op.len()..];
            let uid_before = before.ends_with("uid") || before.ends_with("uid()");
            let zero_after =
                after.starts_with('0') && !after[1..].starts_with(|c: char| c.is_ascii_digit());
            if uid_before && zero_after {
                return true;
            }
            let zero_before = before.ends_with('0')
                && !before[..before.len() - 1].ends_with(|c: char| c.is_ascii_digit());
            let uid_after = after.starts_with("uid") || after.starts_with("euid");
            if zero_before && uid_after {
                return true;
            }
        }
    }
    false
}

/// Rust rules on one code line. Comment lines are not code.
fn rust_rules(code: &str) -> Vec<Rule> {
    let mut rules = Vec::new();
    if compares_uid_with_zero(code) {
        rules.push(Rule::UidZeroCheck);
    }
    if code.contains("root:root") || code.contains("_of(\"root\")") {
        rules.push(Rule::RootOwnerExpectation);
    }
    if code.contains("/usr/local/bin") {
        rules.push(Rule::UsrLocalBinPath);
    }
    if code.contains("chown")
        && (code.contains("Some(0)")
            || code.contains("0:0")
            || code.contains("\"root")
            || code.contains(", 0)")
            || code.contains(", 0,"))
    {
        rules.push(Rule::ChownToRoot);
    }
    rules
}

/// Shell rules on one code line.
fn shell_rules(code: &str) -> Vec<Rule> {
    let squashed: String = code.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut rules = Vec::new();
    if squashed.contains("uid\" = \"0\"")
        || squashed.contains("uid\" != \"0\"")
        || squashed.contains("id -u)\" = \"0\"")
        || squashed.contains("-user 0")
    {
        rules.push(Rule::ShellUidZero);
    }
    rules
}

/// The lines of a Rust file that are production code: everything outside a
/// `#[cfg(test)]` item. An item ends at the brace that closes its block, or
/// at a `;` when it has no block (`#[cfg(test)] mod tests;`).
fn production_lines(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut pending = false;
    let mut depth: i64 = 0;
    let mut in_test_item = false;
    let mut opened = false;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if !in_test_item && trimmed.starts_with("#[cfg(test)]") {
            pending = true;
            continue;
        }
        if pending {
            if trimmed.is_empty() || trimmed.starts_with("#[") {
                continue;
            }
            pending = false;
            in_test_item = true;
            depth = 0;
            opened = false;
        }
        if in_test_item {
            for ch in line.chars() {
                match ch {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            let ended_without_block = !opened && trimmed.ends_with(';');
            if (opened && depth <= 0) || ended_without_block {
                in_test_item = false;
            }
            continue;
        }
        out.push((index + 1, line));
    }
    out
}

/// Whether a file is test code as a whole, by its path or name.
fn is_test_file(rel: &str) -> bool {
    rel.split('/').any(|part| part == "tests")
        || rel.ends_with("tests.rs")
        || rel.ends_with("_tests.rs")
}

/// Findings in one Rust file, outside its test code and its comments.
fn scan_rust(file: &str, text: &str) -> Vec<Finding> {
    production_lines(text)
        .into_iter()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .flat_map(|(line_no, line)| {
            rust_rules(line).into_iter().map(move |rule| Finding {
                file: file.to_string(),
                line: line_no,
                rule,
                text: line.trim().to_string(),
            })
        })
        .collect()
}

/// Findings in one shell script. Comment lines are not code.
fn scan_shell(file: &str, text: &str) -> Vec<Finding> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with('#'))
        .flat_map(|(index, line)| {
            shell_rules(line).into_iter().map(move |rule| Finding {
                file: file.to_string(),
                line: index + 1,
                rule,
                text: line.trim().to_string(),
            })
        })
        .collect()
}

fn collect(dir: &Path, found: &mut Vec<PathBuf>, extension: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, found, extension);
        } else if path.extension().is_some_and(|e| e == extension) {
            found.push(path);
        }
    }
}

/// Every production finding in the workspace.
fn workspace_findings(root: &Path) -> Vec<Finding> {
    let mut rust = Vec::new();
    for dir in ["src", "crates", "workctl"] {
        collect(&root.join(dir), &mut rust, "rs");
    }
    let mut findings = Vec::new();
    for path in rust {
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        if is_test_file(&rel) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        findings.extend(scan_rust(&rel, &text));
    }
    let mut ci = Vec::new();
    collect(&root.join("ci"), &mut ci, "sh");
    for path in ci {
        let rel = path.strip_prefix(root).unwrap().display().to_string();
        let text = std::fs::read_to_string(&path).unwrap();
        findings.extend(scan_shell(&rel, &text));
    }
    findings.sort();
    findings
}

/// One allowlist row: a site, the rule it trips, and why it is legitimate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Allowed {
    file: String,
    rule: String,
    reason: String,
}

/// Parse `file<TAB>rule<TAB>reason` rows. `#` starts a comment line.
fn parse_allowlist(text: &str) -> Result<Vec<Allowed>, String> {
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.splitn(3, '\t').collect();
        let [file, rule, reason] = fields[..] else {
            return Err(format!(
                "{ALLOWLIST} line {}: want file, rule and reason separated by tabs",
                index + 1
            ));
        };
        if reason.trim().is_empty() {
            return Err(format!(
                "{ALLOWLIST} line {}: {file} {rule} has no reason",
                index + 1
            ));
        }
        rows.push(Allowed {
            file: file.trim().to_string(),
            rule: rule.trim().to_string(),
            reason: reason.trim().to_string(),
        });
    }
    Ok(rows)
}

/// Findings no allowlist row covers, and rows that cover no finding.
fn judge(findings: &[Finding], allowed: &[Allowed]) -> (Vec<Finding>, Vec<Allowed>) {
    let covered: BTreeSet<(&str, &str)> = allowed
        .iter()
        .map(|row| (row.file.as_str(), row.rule.as_str()))
        .collect();
    let unlisted = findings
        .iter()
        .filter(|f| !covered.contains(&(f.file.as_str(), f.rule.name())))
        .cloned()
        .collect();
    let used: BTreeSet<(&str, &str)> = findings
        .iter()
        .map(|f| (f.file.as_str(), f.rule.name()))
        .collect();
    let stale = allowed
        .iter()
        .filter(|row| !used.contains(&(row.file.as_str(), row.rule.as_str())))
        .cloned()
        .collect();
    (unlisted, stale)
}

fn render(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| format!("{}:{}: [{}] {}", f.file, f.line, f.rule.name(), f.text))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_scanner_names_a_deliberate_uid_zero_check() {
    let fixture = "fn gate(euid: u32) -> bool {\n    euid == 0\n}\n";
    let found = scan_rust("crates/x/src/gate.rs", fixture);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].rule, Rule::UidZeroCheck);
    assert_eq!(found[0].line, 2);
    assert_eq!(found[0].file, "crates/x/src/gate.rs");
}

#[test]
fn the_scanner_reads_both_sides_and_the_getter_form() {
    for code in [
        "if uid == 0 {",
        "if uid() != 0 {",
        "let r = libc::geteuid()==0;",
        "if 0 == euid {",
        "return m.uid() == 0;",
    ] {
        assert!(compares_uid_with_zero(code), "missed: {code}");
    }
    for code in [
        "let n = uid_count == 0;",
        "if uid == 10 {",
        "if uid == flowd_uid {",
        "let zero = 0;",
    ] {
        assert!(!compares_uid_with_zero(code), "false positive: {code}");
    }
}

#[test]
fn test_code_and_comments_are_not_scanned() {
    let fixture = "\
// a comment that says uid == 0 and /usr/local/bin/flowd
fn real() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        assert_eq!(libc::geteuid(), 0);
        let p = \"/usr/local/bin/flowd\";
    }
}

fn after() -> bool { uid == 0 }
";
    let found = scan_rust("crates/x/src/lib.rs", fixture);
    let lines: Vec<usize> = found.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![13], "{found:?}");
}

#[test]
fn a_cfg_test_file_declaration_ends_without_a_block() {
    let fixture = "#[cfg(test)]\nmod tests;\nfn live() -> bool { uid == 0 }\n";
    let found = scan_rust("crates/x/src/lib.rs", fixture);
    assert_eq!(found.iter().map(|f| f.line).collect::<Vec<_>>(), vec![3]);
}

#[test]
fn the_allowlist_must_name_a_reason_for_every_row() {
    assert!(parse_allowlist("a.rs\tuid-zero-check\t").is_err());
    assert!(parse_allowlist("a.rs\tuid-zero-check\tnames the reason").is_ok());
    assert!(parse_allowlist("# header\n\n").unwrap().is_empty());
}

#[test]
fn no_production_source_assumes_root_outside_the_allowlist() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let findings = workspace_findings(root);
    let allowed = parse_allowlist(&std::fs::read_to_string(root.join(ALLOWLIST)).unwrap())
        .expect("allowlist parses");
    let (unlisted, stale) = judge(&findings, &allowed);
    assert!(
        unlisted.is_empty(),
        "root assumptions outside {ALLOWLIST} (bind to the caller's uid, or refuse by name \
         without a privilege, or allowlist the site with its reason):\n{}",
        render(&unlisted)
    );
    let stale: Vec<String> = stale
        .iter()
        .map(|row| format!("{} [{}]", row.file, row.rule))
        .collect();
    assert!(
        stale.is_empty(),
        "{ALLOWLIST} rows that match no site, remove them: {}",
        stale.join(", ")
    );
}
