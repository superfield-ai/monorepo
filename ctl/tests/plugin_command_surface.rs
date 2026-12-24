//! Every `forgectl <sub>` / `workctl <sub>` invocation named in `plugins/**`
//! must name a subcommand that actually exists in that binary's current
//! command list.
//!
//! The plugin bundles are agent-facing prose, not compiled code: a command
//! can be renamed or retired in `src/lib.rs`/`workctl/src/harness.rs` while a
//! doc still tells an agent to run the old spelling, and nothing catches that
//! until an agent session hits the refusal live. This test closes that gap by
//! reading the real command surface back from the binaries themselves —
//! `forgectl` in-process via its own `clap::Command` (which also sees hidden
//! subcommands like `gh-map`, invisible to `--help`), `workctl` out-of-process
//! via recursive `--help` parsing, since its `Cli` type is private to its
//! binary crate — and comparing every invocation the plugin text names
//! against that ground truth.
//!
//! Extraction is deliberately narrow: only text inside a Markdown code span
//! (single backtick or fenced) is scanned, because prose sentences like "the
//! tool called forgectl and workctl" are full of lowercase words that would
//! otherwise misread as attempted subcommands. Every real invocation in this
//! repo's plugin text is already backtick-wrapped by house style; a plain
//! grep for that pattern is how the inventory below was built.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::CommandFactory;

/// One subcommand path, e.g. `["node", "claim"]` for `forgectl node claim`,
/// or `["claim"]` for `forgectl claim`.
type SubPath = Vec<String>;

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).to_path_buf()
}

/// Recursively collect every subcommand path clap knows about for `forgectl`,
/// including hidden ones (`get_subcommands()` does not filter on
/// `is_hide_set` — only `--help` rendering does) and every depth (`ci grep`,
/// `node sync-plan`, …).
fn forgectl_paths() -> HashSet<SubPath> {
    let mut out = HashSet::new();
    collect_clap_paths(&forgectl::Cli::command(), &mut Vec::new(), &mut out);
    out
}

fn collect_clap_paths(cmd: &clap::Command, prefix: &mut SubPath, out: &mut HashSet<SubPath>) {
    for sub in cmd.get_subcommands() {
        let mut path = prefix.clone();
        path.push(sub.get_name().to_string());
        out.insert(path.clone());
        collect_clap_paths(sub, &mut path, out);
        for alias in sub.get_all_aliases() {
            let mut alias_path = prefix.clone();
            alias_path.push(alias.to_string());
            out.insert(alias_path);
        }
    }
}

/// `workctl`'s `Cli` is `struct Cli` (not `pub`) inside a binary crate with no
/// `lib.rs`, so it cannot be introspected in-process the way `forgectl::Cli`
/// can. Its `--help` tree is walked instead: a group's `--help` prints a
/// `Commands:` section, a leaf's does not, so recursion stops on its own —
/// verified against `workctl loop --help` (no such section) vs. `workctl node
/// --help` (one, in the actual CLI this repo ships) while writing this test.
fn workctl_bin() -> PathBuf {
    // `workctl` belongs to a different package, so `CARGO_BIN_EXE_workctl`
    // does not cover it here — mirrored from the same trick
    // `workctl/tests/standalone.rs` uses in reverse to find `forgectl`: every
    // workspace binary built for `cargo test --workspace` lands beside this
    // test's own executable.
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("workctl");
    assert!(
        path.exists(),
        "workctl not found at {} — build the workspace first (cargo test --workspace builds it)",
        path.display()
    );
    path
}

fn workctl_paths(bin: &Path) -> HashSet<SubPath> {
    let mut out = HashSet::new();
    let mut stack: Vec<SubPath> = vec![Vec::new()];
    let mut guard = 0;
    while let Some(path) = stack.pop() {
        guard += 1;
        assert!(
            guard < 500,
            "workctl's --help tree recursed suspiciously deep — possible cycle"
        );

        let mut args: Vec<&str> = path.iter().map(String::as_str).collect();
        args.push("--help");
        let output = Command::new(bin)
            .args(&args)
            .output()
            .unwrap_or_else(|e| panic!("workctl {:?} --help: {e}", path));
        let text = String::from_utf8_lossy(&output.stdout);

        for name in parse_help_commands(&text) {
            if name == "help" {
                continue;
            }
            let mut child = path.clone();
            child.push(name);
            out.insert(child.clone());
            stack.push(child);
        }
    }
    out
}

/// Parse the subcommand names out of a clap `--help` rendering's `Commands:`
/// section (up to the next blank line or `Options:`/`Arguments:` heading).
/// Absent entirely on a leaf command's `--help` — that is what stops the
/// recursion above.
fn parse_help_commands(help_text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_section = false;
    for line in help_text.lines() {
        if line.trim_end() == "Commands:" {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.trim().is_empty() || line.ends_with(':') {
            break;
        }
        if let Some(name) = line.split_whitespace().next() {
            names.push(name.to_string());
        }
    }
    names
}

/// A `forgectl`/`workctl` invocation found in plugin text, with enough
/// context to report a failure usefully.
struct Invocation {
    file: PathBuf,
    binary: &'static str,
    tokens: Vec<String>,
    context: String,
}

fn is_kebab_token(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Pull every Markdown code span (fenced ``` blocks and inline `spans`) out
/// of a file's text. Extraction, not validation: this only decides what
/// counts as "code" worth scanning for an invocation, the same way the house
/// style already wraps every real command mention in backticks.
fn code_spans(content: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    for (i, fenced_chunk) in content.split("```").enumerate() {
        if i % 2 == 1 {
            // Inside a fenced block: the whole chunk is code (the language
            // tag on its first line included — harmless, it never contains
            // "forgectl"/"workctl").
            spans.push(fenced_chunk);
        } else {
            // Outside a fenced block: only single-backtick inline spans are
            // code, everything else is prose.
            for (j, inline_chunk) in fenced_chunk.split('`').enumerate() {
                if j % 2 == 1 {
                    spans.push(inline_chunk);
                }
            }
        }
    }
    spans
}

/// Find every `forgectl <sub>`/`workctl <sub>` token sequence inside `spans`
/// and record it as a candidate invocation. A bare mention of the binary name
/// with nothing kebab-shaped following it (`` `forgectl` and `workctl` mean
/// the same thing ``) is not an invocation and is skipped.
///
/// Scoped one line at a time, deliberately: a fenced shell block is real
/// code, but a trailing `# then re-run the forgectl command` comment on one
/// of its lines is prose wearing code's clothing, and `forgectl` ending one
/// line with an unrelated word starting the next (`$(command -v forgectl)` /
/// `echo "$FORGECTL"`) is two separate statements, not an invocation —
/// neither should be read as `forgectl echo` or `forgectl command`. A line
/// that is itself a full comment (`#…`, `//…`) is skipped outright; on a
/// line that only trails into one, tokens are cut off at the comment marker.
fn find_invocations(file: &Path, spans: &[&str]) -> Vec<Invocation> {
    let mut found = Vec::new();
    for span in spans {
        for line in span.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            let mut tokens: Vec<&str> = line.split_whitespace().collect();
            if let Some(comment_at) = tokens
                .iter()
                .position(|t| t.starts_with('#') || t.starts_with("//"))
            {
                tokens.truncate(comment_at);
            }

            for i in 0..tokens.len() {
                let cleaned = tokens[i].trim_matches(|c: char| !c.is_ascii_alphanumeric());
                let binary = match cleaned {
                    "forgectl" => "forgectl",
                    "workctl" => "workctl",
                    _ => continue,
                };

                let mut candidate = Vec::new();
                let mut j = i + 1;
                while j < tokens.len() && candidate.len() < 2 {
                    let t = tokens[j].trim_end_matches([',', '.', ':', ';', ')']);
                    if is_kebab_token(t) {
                        candidate.push(t.to_string());
                        j += 1;
                    } else {
                        break;
                    }
                }
                if candidate.is_empty() {
                    continue;
                }
                found.push(Invocation {
                    file: file.to_path_buf(),
                    binary,
                    tokens: candidate,
                    context: line.trim().to_string(),
                });
            }
        }
    }
    found
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// Validate one invocation against the given command tree, checking the
/// two-token path first (`node claim`) and falling back to the one-token
/// path (`claim`) — a second token can just as easily be a feature id
/// (`forgectl claim eng-plan-vendors`) as a nested subcommand name, and both
/// happen to be kebab-shaped.
fn is_valid(tree: &HashSet<SubPath>, tokens: &[String]) -> bool {
    if tokens.len() >= 2 && tree.contains(&tokens[..2].to_vec()) {
        return true;
    }
    tree.contains(&tokens[..1].to_vec())
}

#[test]
fn every_plugin_invocation_names_a_real_subcommand() {
    let root = repo_root();
    let plugins_dir = root.join("plugins");
    assert!(
        plugins_dir.is_dir(),
        "expected {} to exist",
        plugins_dir.display()
    );

    let mut files = Vec::new();
    walk_files(&plugins_dir, &mut files);
    assert!(!files.is_empty(), "found no files under plugins/ to scan");

    let forge_tree = forgectl_paths();
    let work_tree = workctl_paths(&workctl_bin());

    let mut invocations = Vec::new();
    for file in &files {
        let Ok(content) = std::fs::read_to_string(file) else {
            continue; // non-UTF8 file (none expected under plugins/); skip rather than fail on it
        };
        let spans = code_spans(&content);
        invocations.extend(find_invocations(file, &spans));
    }
    assert!(
        invocations.len() >= 40,
        "found only {} candidate invocations across plugins/** — the extraction \
         likely regressed, since a plain grep for backtick-wrapped `forgectl <sub>` \
         finds over 40 today",
        invocations.len()
    );

    let mut invalid = Vec::new();
    for inv in &invocations {
        let tree = match inv.binary {
            "forgectl" => &forge_tree,
            "workctl" => &work_tree,
            _ => unreachable!(),
        };
        if !is_valid(tree, &inv.tokens) {
            invalid.push(format!(
                "{}: `{} {}` — not a real subcommand (near: \"{}\")",
                inv.file.strip_prefix(&root).unwrap_or(&inv.file).display(),
                inv.binary,
                inv.tokens.join(" "),
                inv.context,
            ));
        }
    }

    assert!(
        invalid.is_empty(),
        "plugin text names {} subcommand(s) that don't exist in the current CLI \
         (retired, renamed, or a typo) — an agent following this text would hit \
         a live refusal instead of a build failure:\n{}",
        invalid.len(),
        invalid.join("\n")
    );
}

/// Cross-check the extraction/validation machinery itself against a handful
/// of known-good and known-bad strings, independent of what plugins/**
/// currently contains — this is what a "prove it bites" defeat run for the
/// walk-the-repo test above would otherwise only demonstrate by hand.
#[test]
fn extraction_and_validation_smoke_test() {
    let forge_tree = forgectl_paths();
    assert!(is_valid(&forge_tree, &["show-plan".to_string()]));
    assert!(is_valid(
        &forge_tree,
        &["claim".to_string(), "eng-plan-vendors".to_string()]
    ));
    assert!(is_valid(
        &forge_tree,
        &["node".to_string(), "claim".to_string()]
    ));
    assert!(is_valid(
        &forge_tree,
        &["ci".to_string(), "grep".to_string()]
    ));
    assert!(!is_valid(&forge_tree, &["not-a-command".to_string()]));
    assert!(!is_valid(&forge_tree, &["auto-loop-v2".to_string()]));
    // The stale-premise correction this feature landed under: `tick`,
    // `auto-loop`, `retry-stalled`, `remediate` were expected to be retired
    // by another feature that was ultimately marked wontfix — they are still
    // real subcommands today, and must still validate as such.
    assert!(is_valid(&forge_tree, &["tick".to_string()]));
    assert!(is_valid(&forge_tree, &["auto-loop".to_string()]));
    assert!(is_valid(&forge_tree, &["retry-stalled".to_string()]));
    assert!(is_valid(&forge_tree, &["remediate".to_string()]));
    // Hidden from `--help`, still a real subcommand — this is exactly what
    // in-process clap introspection catches that `--help`-text parsing
    // would not.
    assert!(is_valid(&forge_tree, &["gh-map".to_string()]));

    let spans = code_spans("prose mentions `forgectl` and `workctl` by name, never a real call");
    let invocations = find_invocations(Path::new("scratch.md"), &spans);
    assert!(
        invocations.is_empty(),
        "a bare mention of the binary name must not read as an invocation: {:?}",
        invocations.iter().map(|i| &i.tokens).collect::<Vec<_>>()
    );

    let spans = code_spans("run `FORGECTL_AGENT=<worker> forgectl claim <id>` per feature");
    let invocations = find_invocations(Path::new("scratch.md"), &spans);
    assert_eq!(
        invocations.len(),
        1,
        "{invocations:?}",
        invocations = invocations.iter().map(|i| &i.tokens).collect::<Vec<_>>()
    );
    assert_eq!(invocations[0].tokens, vec!["claim".to_string()]);

    let spans = code_spans("`forgectl not-a-command` was never a real subcommand");
    let invocations = find_invocations(Path::new("scratch.md"), &spans);
    assert_eq!(invocations.len(), 1);
    assert!(!is_valid(&forge_tree, &invocations[0].tokens));
}
