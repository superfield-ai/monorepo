//! `ctl-flow-docs-match-code`: step 1 of the control flow design. Three ctl
//! documents must say what the code and the Cargo manifests say:
//!
//! - the "Workspace crates" table in `docs/architecture.md` has one row per ctl
//!   workspace package, with exactly that package's `[dependencies]` path edges;
//! - no table row in that "Dependencies" section names a crate that is neither
//!   a workspace member nor in `Cargo.lock`;
//! - the marked list in the flow-control paragraph of `docs/architecture.md`
//!   names exactly the non-test files under `workctl/src` that call
//!   `flow_advance(` outside a comment, and the paragraph does not call the
//!   hand-rolled loop retired;
//! - the flowd bullet of the contract in `docs/technical/flowd.md` names CI
//!   triggers and context operations while flowd has them, and does not deny
//!   scheduling.
//!
//! Every input is read at test time through `CARGO_MANIFEST_DIR`, so an edit to
//! a manifest, a workctl source file, or a document turns this red.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn ctl_root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn workspace_root() -> PathBuf {
    ctl_root()
        .parent()
        .expect("ctl/ has a parent: the monorepo root")
        .to_path_buf()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

// ---------------------------------------------------------------- manifests

/// The shared crates under the repository's `crates/` directory that ctl links and its
/// architecture table lists (`flow-crates-move-to-shared-crates`, `contextctl-library-for-products`).
/// They are not ctl packages, but the table still holds one row for each, so a ctl crate's edge to
/// them reads there.
const SHARED_CRATES: [&str; 3] = ["crates/flow", "crates/flow-model", "crates/contextctl"];

/// The quoted entries of the root `Cargo.toml`'s `[workspace] members` list
/// that the table covers: ctl packages (`ctl` itself or a path under `ctl/`) and
/// [`SHARED_CRATES`].
fn ctl_member_dirs(root_manifest: &str) -> Vec<String> {
    members_list(root_manifest).0
}

/// The covered `members` entries, plus the text of the line the reader stopped at (the line that
/// closes the list), so a reader that stops early is found from the failure message. Each line's
/// `#` comment is stripped before the closing `]` is looked for, so a `]` inside a comment never
/// ends the list.
fn members_list(root_manifest: &str) -> (Vec<String>, String) {
    let from = root_manifest
        .find("members = [")
        .expect("the root Cargo.toml has a `members = [` list");
    let body = &root_manifest[from + "members = [".len()..];
    let mut members = Vec::new();
    let mut stopped_at = String::from("<end of file: the members list never closed>");
    for line in body.lines() {
        let code = line.split('#').next().unwrap_or("").trim();
        if code.starts_with(']') {
            stopped_at = line.to_string();
            break;
        }
        if let Some(m) = code.strip_prefix('"').and_then(|l| l.split('"').next()) {
            if m == "ctl" || m.starts_with("ctl/") || SHARED_CRATES.contains(&m) {
                members.push(m.to_string());
            }
        }
    }
    (members, stopped_at)
}

/// The value of `key = "..."` in an inline table or a plain line.
fn quoted_value(text: &str, key: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find(key) {
        let before_ok = i == 0
            || !rest.as_bytes()[i - 1].is_ascii_alphanumeric()
                && rest.as_bytes()[i - 1] != b'-'
                && rest.as_bytes()[i - 1] != b'_';
        let after = rest[i + key.len()..].trim_start();
        if before_ok {
            if let Some(after) = after.strip_prefix('=') {
                let after = after.trim_start();
                if let Some(after) = after.strip_prefix('"') {
                    return after.split('"').next().map(str::to_string);
                }
            }
        }
        rest = &rest[i + key.len()..];
    }
    None
}

/// A package manifest's `[package] name` and the package names of its
/// `[dependencies]` entries that carry a `path`. Panics on a dependency form
/// this reader does not parse, so a new form cannot drop an edge silently.
fn package_and_path_deps(manifest: &str, where_: &str) -> (String, BTreeSet<String>) {
    let mut section = String::new();
    let mut name = None;
    let mut deps = BTreeSet::new();
    for raw in manifest.lines() {
        let line = raw.split(" #").next().unwrap_or("").trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_string();
            assert!(
                !section.starts_with("[dependencies.") && !section.starts_with("[target."),
                "{where_}: `{section}` is a dependency form this test does not read; extend \
                 package_and_path_deps rather than let an edge go unchecked"
            );
            continue;
        }
        if section == "[package]" && name.is_none() {
            if let Some(v) = line
                .strip_prefix("name")
                .map(str::trim_start)
                .and_then(|l| l.strip_prefix('='))
            {
                name = Some(v.trim().trim_matches('"').to_string());
            }
        }
        if section == "[dependencies]" {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            assert!(
                !key.contains('.'),
                "{where_}: `{line}` is a dotted dependency key this test does not read"
            );
            if quoted_value(value, "path").is_some() {
                let package = quoted_value(value, "package").unwrap_or_else(|| key.to_string());
                deps.insert(package);
            }
        }
    }
    (
        name.unwrap_or_else(|| panic!("{where_}: no [package] name")),
        deps,
    )
}

/// Every ctl workspace package, and each shared crate it links, mapped to its workspace-internal
/// `[dependencies]` edges.
fn workspace_manifest_edges() -> BTreeMap<String, BTreeSet<String>> {
    let root = workspace_root();
    let mut edges = BTreeMap::new();
    for dir in ctl_member_dirs(&read(&root.join("Cargo.toml"))) {
        let manifest_path = root.join(&dir).join("Cargo.toml");
        let (name, deps) =
            package_and_path_deps(&read(&manifest_path), &manifest_path.display().to_string());
        edges.insert(name, deps);
    }
    edges
}

fn cargo_lock_names() -> BTreeSet<String> {
    read(&workspace_root().join("Cargo.lock"))
        .lines()
        .filter_map(|l| l.strip_prefix("name = \""))
        .filter_map(|l| l.strip_suffix('"'))
        .map(str::to_string)
        .collect()
}

// ------------------------------------------------------------------- tables

/// The lines from the line equal to `heading` up to the next heading of the
/// same or a higher level.
fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let start = doc
        .lines()
        .scan(0usize, |off, l| {
            let here = *off;
            *off += l.len() + 1;
            Some((here, l))
        })
        .find(|(_, l)| l.trim_end() == heading)
        .map(|(o, _)| o)
        .unwrap_or_else(|| panic!("no heading `{heading}`"));
    let body = &doc[start..];
    let mut end = body.len();
    let mut off = 0;
    for (i, l) in body.lines().enumerate() {
        let hashes = l.chars().take_while(|c| *c == '#').count();
        if i > 0 && hashes > 0 && hashes <= level && l[hashes..].starts_with(' ') {
            end = off;
            break;
        }
        off += l.len() + 1;
    }
    &body[..end]
}

/// The body rows of every markdown table in `text`, as trimmed cells. A
/// header row is the one a `|---` separator follows.
fn table_rows(text: &str) -> Vec<Vec<String>> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut rows = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if !l.starts_with('|') || l.starts_with("|---") || l.starts_with("| ---") {
            continue;
        }
        if lines
            .get(i + 1)
            .is_some_and(|n| n.starts_with("|---") || n.starts_with("| ---"))
        {
            continue;
        }
        let cells = l
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect();
        rows.push(cells);
    }
    rows
}

fn backticked(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// A crate cell, `` `forge-core` `` or `clap (4)`, as a bare crate name.
fn crate_cell(cell: &str) -> String {
    let bare = cell.split(" (").next().unwrap_or(cell);
    bare.trim().trim_matches('`').to_string()
}

/// Every way the "Workspace crates" table `section_text` disagrees with
/// `manifests`. Empty when they agree.
fn dependency_table_mismatches(
    section_text: &str,
    manifests: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = BTreeMap::new();
    for row in table_rows(section_text) {
        let name = crate_cell(&row[0]);
        let deps: BTreeSet<String> = row
            .get(1)
            .map(|c| backticked(c).into_iter().collect())
            .unwrap_or_default();
        if seen.insert(name.clone(), deps).is_some() {
            problems.push(format!("`{name}` has more than one row"));
        }
    }
    for (name, deps) in &seen {
        let Some(want) = manifests.get(name) else {
            problems.push(format!("row `{name}` is not a ctl workspace package"));
            continue;
        };
        for extra in deps.difference(want) {
            problems.push(format!(
                "row `{name}` lists `{extra}`, which is not one of its [dependencies] path edges"
            ));
        }
        for missing in want.difference(deps) {
            problems.push(format!(
                "row `{name}` omits its [dependencies] edge to `{missing}`"
            ));
        }
    }
    for name in manifests.keys().filter(|n| !seen.contains_key(*n)) {
        problems.push(format!("ctl workspace package `{name}` has no row"));
    }
    problems
}

fn architecture() -> String {
    read(&ctl_root().join("docs/architecture.md"))
}

#[test]
fn a_bracket_in_a_members_comment_does_not_end_the_list() {
    let manifest = "[workspace]\nmembers = [\n  \"crates/sharp\",\n  # see [workspace.dependencies].\n  # a [quoted-free] note ]\n  \"ctl\",\n  \"ctl/crates/a\", # trailing ] here\n  \"crates/flow\",\n  \"crates/flow-model\",\n  \"crates/contextctl\",\n  \"ccsd/x\",\n]\nresolver = \"2\"\n";
    let (members, stopped_at) = members_list(manifest);
    assert_eq!(
        members,
        [
            "ctl",
            "ctl/crates/a",
            "crates/flow",
            "crates/flow-model",
            "crates/contextctl"
        ]
    );
    assert_eq!(stopped_at, "]");
}

#[test]
fn dependency_table_matches_workspace_manifests() {
    let doc = architecture();
    let manifests = workspace_manifest_edges();
    assert!(
        manifests.len() > 20,
        "found only {} ctl packages; the members reader is broken (it stopped at the line: {:?})",
        manifests.len(),
        members_list(&read(&workspace_root().join("Cargo.toml"))).1
    );
    let problems = dependency_table_mismatches(section(&doc, "### Workspace crates"), &manifests);
    assert!(
        problems.is_empty(),
        "docs/architecture.md \"Workspace crates\" disagrees with the manifests:\n{}",
        problems.join("\n")
    );
}

/// The "Workspace crates" table as it stood before this feature.
const STALE_TABLE: &str = "### Workspace crates

| Crate | Internal deps |
|---|---|
| `forge-core` | none |
| `forge-git` | `forge-core`, `serde_json` |
| `forge-ci` | `forge-core`, `forge-git`, `forge-flow`, `forge-sandbox`, `serde`, `serde_json` |
| `forge-workflow` | `forge-core`, `forge-git`, `forge-ci` |
| `forge-flow` | `forge-core`, `serde_yaml` |
| `forge-supervisor` | `serde`, `serde_yaml` |
| `forge-agent` | `forge-core`, `serde_json` |
| `forgectl` | `forge-core`, `forge-git`, `forge-ci`, `forge-workflow` (and `forge-flow` transitively, through `forge-ci`) |
| `workctl` | `forge-core`, `forge-flow`, `forge-ci`, `forge-agent`, `serde_json` (no longer `forge-supervisor` — see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run)) |
";

#[test]
fn stale_dependency_table_is_refused() {
    let problems = dependency_table_mismatches(STALE_TABLE, &workspace_manifest_edges());
    let all = problems.join("\n");
    assert!(
        problems
            .iter()
            .any(|p| p.contains("`forge-supervisor` is not a ctl workspace package")),
        "the stale table's forge-supervisor row was not refused:\n{all}"
    );
    assert!(
        problems.iter().any(|p| p
            .contains("row `forge-ci` omits its [dependencies] edge to `forge-flowd-protocol`")),
        "the stale table's missing forge-ci -> forge-flowd-protocol edge was not refused:\n{all}"
    );
}

#[test]
fn dependencies_section_names_no_missing_crate() {
    let doc = architecture();
    let known: BTreeSet<String> = workspace_manifest_edges()
        .into_keys()
        .chain(cargo_lock_names())
        .collect();
    let mut problems = Vec::new();
    for row in table_rows(section(&doc, "## Dependencies")) {
        let mut names = vec![crate_cell(&row[0])];
        if let Some(cell) = row.get(1) {
            names.extend(backticked(cell));
        }
        for name in names.into_iter().filter(|n| !known.contains(n)) {
            problems.push(format!(
                "row `{}` names `{name}`, which is neither a workspace member nor in Cargo.lock",
                crate_cell(&row[0])
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

// ---------------------------------------------------------------- flow loop

/// `src` with every `//` and (nested) `/* */` comment removed. String, raw
/// string and char literals are kept and skipped over, so a `/*` inside one
/// does not open a comment.
fn strip_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            let mut depth = 0;
            while i < b.len() {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if b[i] == b'r'
            && (b.get(i + 1) == Some(&b'"') || b.get(i + 1) == Some(&b'#'))
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let mut j = i + 1;
            let mut hashes = 0;
            while b.get(j) == Some(&b'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) != Some(&b'"') {
                out.push(b[i]);
                i += 1;
                continue;
            }
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let end = b[j + 1..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map(|p| j + 1 + p + close.len())
                .unwrap_or(b.len());
            out.extend_from_slice(&b[i..end]);
            i = end;
        } else if b[i] == b'"' {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.extend_from_slice(&b[start..i]);
        } else if b[i] == b'\'' && (b.get(i + 1) == Some(&b'\\') || b.get(i + 2) == Some(&b'\'')) {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'\'' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.extend_from_slice(&b[start..i]);
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()))
    {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The non-test files under `workctl/src`, relative to `ctl/`, that call
/// `flow_advance(` outside a comment. A file under a `tests` directory, or
/// named `tests.rs` or `*_tests.rs`, is a test file.
fn flow_advancing_files() -> BTreeSet<String> {
    let ctl = ctl_root();
    let mut files = Vec::new();
    rust_files(&ctl.join("workctl/src"), &mut files);
    files
        .into_iter()
        .filter(|p| {
            let rel = p.strip_prefix(&ctl).expect("under ctl/");
            let is_test = rel.components().any(|c| c.as_os_str() == "tests")
                || p.file_stem()
                    .is_some_and(|s| s == "tests" || s.to_string_lossy().ends_with("_tests"));
            !is_test
        })
        .filter(|p| strip_comments(&read(p)).contains("flow_advance("))
        .map(|p| {
            p.strip_prefix(&ctl)
                .expect("under ctl/")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

const LIST_BEGIN: &str = "<!-- flow-advancing-files:begin -->";
const LIST_END: &str = "<!-- flow-advancing-files:end -->";

/// The flow-control paragraph: the `### Architecture` section that ends where
/// `## Dependencies` starts.
fn flow_control_paragraph(doc: &str) -> &str {
    let end = doc
        .find("\n## Dependencies\n")
        .expect("docs/architecture.md has `## Dependencies`");
    let start = doc[..end]
        .rfind("\n### Architecture\n")
        .expect("an `### Architecture` section precedes `## Dependencies`");
    &doc[start..end]
}

/// Every way `paragraph`'s marked list disagrees with `advancing`, plus a
/// retired-loop claim. Empty when they agree.
fn flow_loop_mismatches(paragraph: &str, advancing: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    if paragraph.contains("loop is retired") {
        problems.push("the paragraph says the hand-rolled loop is retired".to_string());
    }
    let listed: BTreeSet<String> = match (paragraph.find(LIST_BEGIN), paragraph.find(LIST_END)) {
        (Some(b), Some(e)) if b < e => paragraph[b + LIST_BEGIN.len()..e]
            .lines()
            .filter_map(|l| l.trim().strip_prefix("- "))
            .filter_map(|l| backticked(l).into_iter().next())
            .collect(),
        _ => {
            problems.push(format!(
                "the paragraph has no `{LIST_BEGIN}` … `{LIST_END}` list"
            ));
            BTreeSet::new()
        }
    };
    for missing in advancing.difference(&listed) {
        problems.push(format!(
            "`{missing}` calls flow_advance( and the list does not name it"
        ));
    }
    for extra in listed.difference(advancing) {
        problems.push(format!(
            "the list names `{extra}`, which does not call flow_advance( outside a comment"
        ));
    }
    problems
}

#[test]
fn flow_loop_claim_names_every_advancing_file() {
    assert_comment_stripper_keeps_code_and_drops_comments();
    let doc = architecture();
    let advancing = flow_advancing_files();
    assert!(
        !advancing.is_empty(),
        "no workctl file calls flow_advance(; the file walk is broken"
    );
    let problems = flow_loop_mismatches(flow_control_paragraph(&doc), &advancing);
    assert!(
        problems.is_empty(),
        "docs/architecture.md's flow-control paragraph disagrees with workctl/src:\n{}",
        problems.join("\n")
    );
}

#[test]
fn flow_loop_claim_missing_a_file_is_refused() {
    let advancing = flow_advancing_files();
    assert!(
        advancing.contains("workctl/src/harness.rs"),
        "the fixture assumes harness.rs advances a flow: {advancing:?}"
    );
    let fixture = format!(
        "### Architecture\n\nOne loop advances a flow.\n\n{LIST_BEGIN}\n{}\n{LIST_END}\n",
        advancing
            .iter()
            .filter(|f| !f.ends_with("harness.rs"))
            .map(|f| format!("- `{f}`: advances a flow."))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let problems = flow_loop_mismatches(&fixture, &advancing);
    assert!(
        problems.iter().any(|p| p.contains("harness.rs")),
        "a list without harness.rs was not refused: {problems:?}"
    );
    let retired = format!("{fixture}\nThe hand-rolled loop is retired.\n");
    assert!(flow_loop_mismatches(&retired, &advancing)
        .iter()
        .any(|p| p.contains("retired")));
}

/// The comment stripper `flow_advancing_files` relies on: a commented-out call
/// is not a call, and a `/*` inside a literal opens no comment.
fn assert_comment_stripper_keeps_code_and_drops_comments() {
    let src = "let a = \"/* not a comment\"; db.flow_advance(x);\n/* db.flow_advance(y); /* nested */ */\n// db.flow_advance(z);\nlet r = r#\"/*\"#; let c = '\"'; fn f<'a>() {}";
    let out = strip_comments(src);
    assert_eq!(out.matches("flow_advance(").count(), 1, "{out}");
    assert!(out.contains("fn f<'a>() {}"), "{out}");
}

// -------------------------------------------------------------------- flowd

/// Every way the flowd bullet of `contract` disagrees with what flowd has.
fn flowd_bullet_mismatches(
    contract: &str,
    has_triggers: bool,
    has_context_ops: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let lines: Vec<&str> = contract.lines().collect();
    let Some(from) = lines
        .iter()
        .position(|l| l.trim_start().starts_with("- **flowd**"))
    else {
        return vec!["the contract has no `- **flowd**` bullet".to_string()];
    };
    let bullet = std::iter::once(lines[from])
        .chain(
            lines[from + 1..]
                .iter()
                .copied()
                .take_while(|l| !l.trim_start().starts_with("- ")),
        )
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if has_triggers && bullet.contains("no scheduling") {
        problems.push(
            "the flowd bullet says `no scheduling` while flowd runs a trigger scheduler"
                .to_string(),
        );
    }
    if has_triggers && !bullet.contains("ci trigger") {
        problems.push("the flowd bullet does not name CI triggers".to_string());
    }
    if has_context_ops && !bullet.contains("context operation") {
        problems.push("the flowd bullet does not name context operations".to_string());
    }
    if !bullet.contains("no plan model") {
        problems.push("the flowd bullet dropped `no plan model`".to_string());
    }
    problems
}

#[test]
fn flowd_contract_states_triggers_and_context_operations() {
    let ctl = ctl_root();
    let has_triggers = ctl.join("crates/flowd/src/triggers.rs").is_file();
    let has_context_ops = ctl.join("crates/flowd-authority/src/context_ops").is_dir();
    let doc = read(&ctl.join("docs/technical/flowd.md"));
    let contract = section(&doc, "### Separation of concerns, as a contract");
    let problems = flowd_bullet_mismatches(contract, has_triggers, has_context_ops);
    assert!(
        problems.is_empty(),
        "docs/technical/flowd.md flowd bullet:\n{}",
        problems.join("\n")
    );

    let stale = "### Separation of concerns, as a contract\n\n\
- **flowd** owns operator policy and everything that must not exist inside\n  \
the agent's uid: grant resolution, secret delivery, container spawn,\n  \
output scrubbing, gate-family execution, the gate audit log. Per-node.\n  \
No plan model, no DAG, no scheduling.\n\
- **forgectl** stays a stateless CLI over the plan model.\n";
    let refused = flowd_bullet_mismatches(stale, true, true);
    assert!(
        refused.iter().any(|p| p.contains("no scheduling")),
        "the old flowd sentence was not refused: {refused:?}"
    );
}
