//! `fctl` was retired as a second name for this binary: `Cargo.toml` used to
//! declare two `[[bin]]` targets, `forgectl` and `fctl`, for the same
//! `src/main.rs`-plus-`src/bin/fctl.rs` pair, and 148 Rust/TOML references
//! plus 104 doc/plugin/hook references spelled the short name instead of the
//! one the binary actually answers to (the version banner, clap's usage
//! output, every capability refusal all say `forgectl`, never `fctl`).
//!
//! Two invariants worth enforcing so a later edit cannot quietly bring the
//! second name back:
//!
//!   1. `Cargo.toml` declares exactly one `[[bin]]`, named `forgectl`, and
//!      `src/bin/` carries no `fctl.rs` (or any other stray bin source).
//!   2. No tracked Rust, TOML, Markdown, JSON or shell file spells `fctl` as
//!      a whole word outside a file that also documents the retirement —
//!      checked by requiring "retired" to appear somewhere in the same file,
//!      which is true of every file that still mentions the old name today
//!      (the eight `/forgectl:*` command docs, the workflow skill, the Stop
//!      hook script, and `docs/architecture.md`) and would not be true of a
//!      fresh, undocumented reintroduction.
//!
//! Both are real regressions this test can be made to fail: see the defeat
//! runs recorded in the one-binary-name feature notes — reintroducing a
//! second `[[bin]]` trips invariant 1, and adding a bare `fctl` mention to a
//! file with no "retired" anywhere in it trips invariant 2.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).to_path_buf()
}

fn git_metadata_available() -> bool {
    let ok = std::process::Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(repo_root())
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("the repository root is not inside a git work tree");
    }
    ok
}

/// Word-boundary search: `needle` must not be glued to an identifier
/// character, or a hyphen, on either side, so this does not fire on
/// `forgectl` (no `fctl` substring at all), on env vars like `FORGECTL_BIN`
/// (underscore-joined, and wrong case besides), or on an unrelated kebab-case
/// id that merely starts or ends with the four letters — `fctl-defects` and
/// `fctl-backup-command` are real, still-existing plan group/feature ids
/// (see `../ctl.plan`) that predate and have nothing to do with the binary
/// rename this file guards; treating the hyphen as identifier-joining is
/// what keeps this test from flagging them as a live reference to the
/// retired command name. Confirmed by grepping this tracked tree for any
/// *other* hyphen-adjacent `fctl` — `git ls-files ... | xargs grep -nE
/// '(^|[^a-zA-Z0-9_-])fctl-|-fctl([^a-zA-Z0-9_]|$)'` — which returns only
/// that one `fctl-defects` line, so no real command-name mention depends on
/// a hyphen boundary to be caught. Case-sensitive on purpose: `FCTL` does
/// not appear anywhere and adding case-insensitivity would only invite false
/// positives from unrelated words.
fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let idx = start + pos;
        let before_ok = idx == 0 || !is_ident(bytes[idx - 1]);
        let after_ok = idx + nlen >= bytes.len() || !is_ident(bytes[idx + nlen]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + nlen;
    }
    false
}

/// Every file `git ls-files` tracks, repo-root-relative, restricted to the
/// extensions criterion 4 names: Rust, TOML, Markdown, JSON and shell.
fn tracked_text_files() -> Vec<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["ls-files"])
        .current_dir(repo_root())
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let exts = ["rs", "toml", "md", "json", "sh"];
    text.lines()
        .map(PathBuf::from)
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| exts.contains(&e))
                .unwrap_or(false)
        })
        .collect()
}

#[test]
fn cargo_toml_declares_exactly_one_bin_target_named_forgectl() {
    let manifest = std::fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    let bin_tables = manifest.matches("[[bin]]").count();
    assert_eq!(
        bin_tables, 1,
        "Cargo.toml must declare exactly one [[bin]] target now that fctl is \
         retired; found {bin_tables}:\n{manifest}"
    );

    // The one target must actually be named forgectl, not merely counted.
    let after = manifest.split("[[bin]]").nth(1).unwrap();
    let name_line = after
        .lines()
        .find(|l| l.trim_start().starts_with("name"))
        .unwrap_or("");
    assert!(
        name_line.contains("forgectl") && !contains_word(name_line, "fctl"),
        "the sole [[bin]] target must be named forgectl, got: {name_line:?}"
    );
}

#[test]
fn no_fctl_bin_source_remains() {
    let bin_dir = repo_root().join("src/bin");
    if !bin_dir.exists() {
        return; // nothing to check; also satisfies the invariant
    }
    let stray: Vec<_> = std::fs::read_dir(&bin_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        stray.is_empty(),
        "src/bin/ must be empty (fctl.rs retired), found: {stray:?}"
    );
}

/// Criterion 4: a grep for the retired name as a command name comes back
/// empty outside a deliberate historical note. Operationalized as: any
/// tracked Rust/TOML/Markdown/JSON/shell file that still spells `fctl` as a
/// whole word must also contain the word "retired" somewhere, which is how
/// every legitimate historical mention in this tree already reads today (it
/// explains that fctl used to be a name and no longer is). A stray
/// reintroduction — someone typing `fctl show-plan` into a fresh doc — has no
/// reason to contain "retired" and trips this.
#[test]
fn fctl_survives_only_in_files_that_document_its_retirement() {
    if !git_metadata_available() {
        return;
    }
    let root = repo_root();
    let mut violations = Vec::new();
    for rel in tracked_text_files() {
        let full = root.join(&rel);
        let Ok(text) = std::fs::read_to_string(&full) else {
            continue; // not UTF-8 text; not a place a word "fctl" could be read
        };
        if !contains_word(&text, "fctl") {
            continue;
        }
        if !text.to_ascii_lowercase().contains("retired") {
            let offending_lines: Vec<String> = text
                .lines()
                .enumerate()
                .filter(|(_, l)| contains_word(l, "fctl"))
                .map(|(i, l)| format!("  {}:{}: {}", rel.display(), i + 1, l.trim()))
                .collect();
            violations.push(format!(
                "{} mentions fctl but never says \"retired\":\n{}",
                rel.display(),
                offending_lines.join("\n")
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "found live-looking references to the retired fctl name:\n{}",
        violations.join("\n\n")
    );
}

/// Sanity check on the check above: it must actually be able to see the
/// documented historical mentions, not just find nothing because the search
/// itself is broken (wrong extension list, wrong root, git ls-files empty).
/// Without this, invariant 2 could regress to "loops over zero files" and
/// still report green.
#[test]
fn the_retirement_check_actually_scans_the_known_historical_files() {
    if !git_metadata_available() {
        return;
    }
    let files = tracked_text_files();
    assert!(
        files.len() > 50,
        "expected dozens of tracked text files, got {}; git ls-files is \
         probably not running from the repo root",
        files.len()
    );
    let root = repo_root();
    let known_mentions = [
        "plugins/forgectl/skills/demo-loop/SKILL.md",
        "plugins/forgectl/scripts/trunk-clean-check.sh",
        "docs/architecture.md",
    ];
    for rel in known_mentions {
        assert!(
            files.contains(&PathBuf::from(rel)),
            "{rel} should be among the tracked text files scanned"
        );
        let text = std::fs::read_to_string(root.join(rel)).unwrap();
        assert!(
            contains_word(&text, "fctl"),
            "{rel} is expected to still carry a historical fctl mention"
        );
        assert!(
            text.to_ascii_lowercase().contains("retired"),
            "{rel} is expected to document the retirement"
        );
    }
}
