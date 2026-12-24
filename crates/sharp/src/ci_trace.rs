//! The trace of a pushed commit: what changed, what it reaches, and which checks must run
//! (the verb `ci-trace` of `docs/git-backed-design.md` §10).
//!
//! Plan: forge prototype plan section 4.6 and owner decision 24 (`docs/prototypes/forge-prototype-plan.md`).
//! Intent: CI memory is this trace. Nothing is remembered from an earlier run. A caller that holds a bare
//!         repository names the trunk commit and the candidate commit, and gets one JSON object that says what
//!         changed by meaning, what each change reaches, which checks run, and the reason for each.
//! Approach: the verb `ci-trace`. It reads the boundary map from the base commit, never from the head, so a
//!           candidate cannot narrow its own checks. It places every changed path by one rule, in this order: the
//!           map itself, a file that tells cargo or the compiler what to do, a Rust file, a file a boundary of the
//!           map names, a document no Rust file embeds. A path no rule places runs everything. For the Rust files
//!           and the entry points of the boundaries that fired it writes the head tree into a scratch directory of
//!           its own, asks cargo for the workspace layout, and runs the walk of [`crate::symbol_graph`]. Every
//!           refusal of that walk runs everything, with the reason.
//! Status: implemented, compile only. Ran on the forge demo, no test.
//!
//! # The boundary map
//!
//! One optional file of the repository, [`MAP_PATH`]:
//!
//! ```yaml
//! version: 1
//! boundaries:
//!   - name: rates-table
//!     when:
//!       - data/*.json
//!     walk_from:
//!       - pricing/src/lib.rs::load_rates
//! ```
//!
//! `when` holds globs over repository paths: `*` and `?` stay inside one path part, and `**` crosses parts.
//! `walk_from` holds items of the Rust program as `<file>::<item path in the file>`, the path the walk itself
//! uses (`tests::helper`, `impl Greeter for English::greet`). When a changed file matches a glob, the walk starts
//! at those items and selects the tests that reach them. An entry only adds starting points. It never removes a
//! check.
//!
//! # What it does not know
//!
//! The map is the author's statement. Nothing here checks that the named item is where the file is read. A check
//! that is any other command has no graph, so it always runs. The base commit is taken as green: a test that
//! fails on the base and that the change does not reach is not run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, ObjectId, Repo};
use crate::symbol_graph::{self, EntryPoint, ForgeSelect, SelectOptions};

/// Where the boundary map lives in a repository.
pub const MAP_PATH: &str = ".forgectl/boundaries.yaml";
/// The schema name of the trace.
pub const SCHEMA: &str = "sharp.ci-trace.v1";
/// The most time one trace may take. The merge-run contract gives up at the same limit
/// (`docs/engineering-strategy.md`, "Symbol-level merge runs").
pub const TIME_LIMIT_SECS: u64 = 300;
/// The most boundaries a map may hold, and the most globs or entry points one boundary may hold.
pub const MAX_BOUNDARIES: usize = 64;
pub const MAX_PER_BOUNDARY: usize = 16;
/// The largest map this module reads.
const MAX_MAP_BYTES: usize = 64 * 1024;
/// The most entries one list of the trace holds. A longer list is cut and counted.
const MAX_LISTED: usize = 200;

/// A check that runs the Rust tests of the project. It takes the selection.
pub const KIND_RUST_TESTS: &str = "rust-tests";
/// Any other command. It has no graph.
pub const KIND_COMMAND: &str = "command";

// ── The map ──────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MapFile {
    version: u32,
    #[serde(default)]
    boundaries: Vec<Boundary>,
}

/// One entry of the map.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boundary {
    pub name: String,
    pub when: Vec<String>,
    pub walk_from: Vec<String>,
}

fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '\n', '\0'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Split `<file>::<item path>` at the end of the file name.
fn entry_point(text: &str) -> Option<(&str, &str)> {
    let at = text.find(".rs::")? + 3;
    let (file, item) = (&text[..at], &text[at + 2..]);
    (plain_path(file) && !item.trim().is_empty()).then_some((file, item))
}

/// Read a map. `Err` says what is wrong with it, for the trace.
pub fn parse_map(text: &str) -> Result<Vec<Boundary>, String> {
    if text.len() > MAX_MAP_BYTES {
        return Err(format!("the map is larger than {MAX_MAP_BYTES} bytes"));
    }
    let file: MapFile = serde_saphyr::from_str(text).map_err(|e| format!("YAML: {e}"))?;
    if file.version != 1 {
        return Err(format!("version {} is not 1", file.version));
    }
    if file.boundaries.len() > MAX_BOUNDARIES {
        return Err(format!("more than {MAX_BOUNDARIES} boundaries"));
    }
    let mut names = BTreeSet::new();
    for b in &file.boundaries {
        let named = !b.name.is_empty()
            && b.name.len() <= 64
            && b.name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'));
        if !named {
            return Err(format!(
                "the name {:?} is not 1 to 64 letters, digits, `-`, `_` or `.`",
                b.name
            ));
        }
        if !names.insert(b.name.as_str()) {
            return Err(format!("two boundaries are named `{}`", b.name));
        }
        let sized = |n: usize| (1..=MAX_PER_BOUNDARY).contains(&n);
        if !sized(b.when.len()) || !sized(b.walk_from.len()) {
            return Err(format!(
                "boundary `{}` needs 1 to {MAX_PER_BOUNDARY} entries in `when` and in `walk_from`",
                b.name
            ));
        }
        if let Some(glob) = b.when.iter().find(|g| !plain_path(g)) {
            return Err(format!(
                "boundary `{}`: `{glob}` is not a glob over repository paths",
                b.name
            ));
        }
        if let Some(entry) = b.walk_from.iter().find(|e| entry_point(e).is_none()) {
            return Err(format!(
                "boundary `{}`: `{entry}` is not `<file>.rs::<item path in the file>`",
                b.name
            ));
        }
    }
    Ok(file.boundaries)
}

/// Whether `glob` matches `path`. `*` and `?` stay inside one path part, and `**` crosses parts.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    fn part(g: &[u8], p: &[u8]) -> bool {
        match (g.first(), p.first()) {
            (None, None) => true,
            (Some(b'*'), _) => part(&g[1..], p) || (!p.is_empty() && part(g, &p[1..])),
            (Some(b'?'), Some(_)) => part(&g[1..], &p[1..]),
            (Some(a), Some(b)) if a == b => part(&g[1..], &p[1..]),
            _ => false,
        }
    }
    fn parts(g: &[&str], p: &[&str]) -> bool {
        match g.first() {
            None => p.is_empty(),
            Some(&"**") => parts(&g[1..], p) || (!p.is_empty() && parts(g, &p[1..])),
            Some(first) => {
                !p.is_empty() && part(first.as_bytes(), p[0].as_bytes()) && parts(&g[1..], &p[1..])
            }
        }
    }
    let g: Vec<&str> = glob.split('/').collect();
    let p: Vec<&str> = path.split('/').collect();
    parts(&g, &p)
}

// ── The trace ────────────────────────────────────────────────────────────────

/// What the caller asks.
#[derive(Debug, Clone)]
pub struct TraceRequest {
    /// The trunk commit the change is measured from. A full object id.
    pub base_oid: String,
    /// The candidate commit. A full object id.
    pub head_oid: String,
    /// The path of the boundary map in the base commit.
    pub map_path: String,
    /// The caller asked for a full run, with its own words for why.
    pub force_full: Option<String>,
    /// The checks of the run, in order: an id and [`KIND_RUST_TESTS`] or [`KIND_COMMAND`].
    pub checks: Vec<(String, String)>,
    /// A directory for the head's files. `None` makes a temporary one and removes it.
    pub scratch: Option<PathBuf>,
    pub time_limit: Duration,
}

/// Why everything runs. `cause` is a stable name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
    pub cause: String,
    pub detail: String,
}

/// One changed path and the rule that placed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedPath {
    pub path: String,
    /// `added`, `modified`, `deleted` or `renamed`.
    pub kind: String,
    /// `rust-items`, `equal-by-meaning`, `boundary`, `document`, or `not-placed`.
    pub placed_by: String,
    /// The changed items of a Rust file, as `<item path>: <body|signature|docs|added|removed>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
    /// The boundaries whose globs match the path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundaries: Vec<String>,
    /// One sentence for a reader.
    pub note: String,
}

/// One boundary that fired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    pub name: String,
    pub matched: Vec<String>,
    pub walk_from: Vec<String>,
}

/// What the map was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapSeen {
    pub path: String,
    /// The commit the map was read from: always the base.
    pub read_from: String,
    pub present: bool,
    pub boundaries: usize,
}

/// What one check does in this run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDecision {
    pub id: String,
    pub kind: String,
    /// `everything`: the check runs whole. `selected`: it runs the selected tests. `not_reached`: it does not
    /// run. `always`: a command with no graph, which runs whatever changed.
    pub run: String,
    pub reason: String,
}

/// The selected tests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tests {
    pub selected: Vec<String>,
    /// One argument list for each `cargo test` call that runs exactly the selected tests.
    pub cargo_test_args: Vec<Vec<String>>,
    /// Doc tests can reach the change, so `cargo test --doc --workspace` is one of the calls.
    pub doctests: bool,
    /// How many `#[test]` and `#[tokio::test]` lines the head's Rust files hold. A count of text, for a reader.
    pub in_tree_by_text_scan: Option<usize>,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trace {
    pub schema: String,
    pub base_oid: String,
    pub head_oid: String,
    /// `selected` or `everything`.
    pub mode: String,
    /// Why everything runs, first cause first. Empty when `mode` is `selected`.
    pub everything_because: Vec<Cause>,
    pub map: MapSeen,
    pub changed: Vec<ChangedPath>,
    /// How many changed paths `changed` leaves out.
    pub changed_left_out: usize,
    pub boundaries_fired: Vec<Fired>,
    /// What each starting point reached.
    pub reach: Vec<symbol_graph::Reach>,
    pub tests: Tests,
    pub checks: Vec<CheckDecision>,
    /// Whether the walk over rust-analyzer's answers visited an item, and how many it visited.
    pub graph_walked: bool,
    pub items_visited: usize,
    pub elapsed_ms: u64,
}

fn cause(name: &str, detail: impl Into<String>) -> Cause {
    Cause {
        cause: name.to_string(),
        detail: detail.into(),
    }
}

/// The stable name for a refusal of the walk, from its sentence.
fn cause_of_walk(reason: &str) -> &'static str {
    let starts = |p: &str| reason.starts_with(p);
    if starts("rust-analyzer error") || starts("no async runtime") {
        "analyzer_error"
    } else if reason.contains("entry point") || reason.contains("is not an item of") {
        "boundary_entry_unresolved"
    } else if reason.contains("time limit") {
        "time_limit"
    } else if starts("the reach passed") {
        "walk_limit"
    } else if starts("file added, removed or renamed") {
        "rust_file_added_removed_renamed"
    } else if starts("cargo metadata") {
        "cargo_metadata_failed"
    } else {
        "rust_change_not_placed"
    }
}

/// Whether a file at `path` tells cargo, rustup or rust-analyzer what to build or which programs to run.
fn is_build_input(path: &str) -> bool {
    let mut parts = path.rsplit('/');
    let name = parts.next().unwrap_or("");
    matches!(
        name,
        "Cargo.toml"
            | "Cargo.lock"
            | "build.rs"
            | "rust-toolchain"
            | "rust-toolchain.toml"
            | "rust-analyzer.toml"
            | ".rust-analyzer.toml"
    ) || path.split('/').any(|part| part == ".cargo")
}

fn kind_word(kind: &ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Modified => "modified",
        ChangeKind::Deleted => "deleted",
        ChangeKind::Renamed { .. } => "renamed",
    }
}

fn commit(repo: &Repo, oid: &str, what: &str) -> Result<gitlib::Commit, SharpError> {
    let id = ObjectId::from_hex(oid)
        .map_err(|e| SharpError::Usage(format!("{what} is not a full object id: {e}")))?;
    gitlib::read_commit(repo, id)
}

/// Run `cargo metadata` in `dir`, offline and with no dependency resolution, until `deadline`.
fn cargo_metadata(dir: &Path, deadline: Instant) -> Result<Value, String> {
    use std::io::Read;
    let mut child = std::process::Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--offline",
            "--no-deps",
        ])
        .current_dir(dir)
        .env("CARGO_NET_OFFLINE", "true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cargo metadata: cannot run cargo: {e}"))?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_thread = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = out.read_to_string(&mut text);
        text
    });
    let err_thread = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        text
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cargo metadata ran past the time limit".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("cargo metadata: {e}")),
        }
    };
    let (stdout, stderr) = (
        out_thread.join().unwrap_or_default(),
        err_thread.join().unwrap_or_default(),
    );
    if !status.success() {
        let said: String = stderr.trim().chars().take(400).collect();
        return Err(format!("cargo metadata failed: {said}"));
    }
    serde_json::from_str(&stdout).map_err(|e| format!("cargo metadata printed no JSON: {e}"))
}

fn count_tests(dir: &Path) -> usize {
    symbol_graph::rust_files(dir)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|text| {
            text.lines()
                .map(str::trim_start)
                .filter(|l| l.starts_with("#[test]") || l.starts_with("#[tokio::test"))
                .count()
        })
        .sum()
}

/// Compute the trace. An `Err` is a request that names nothing readable. Everything else is a trace, and every
/// doubt in it is `mode: everything` with the cause.
pub fn trace(repo: &Repo, request: &TraceRequest) -> Result<Trace, SharpError> {
    let started = Instant::now();
    let deadline = started + request.time_limit;
    let base = commit(repo, &request.base_oid, "--base")?;
    let head = commit(repo, &request.head_oid, "--head")?;
    for (id, kind) in &request.checks {
        if kind != KIND_RUST_TESTS && kind != KIND_COMMAND {
            return Err(SharpError::Usage(format!(
                "check `{id}` has the kind `{kind}`, which is not `{KIND_RUST_TESTS}` or `{KIND_COMMAND}`"
            )));
        }
    }
    let mut t = Trace {
        schema: SCHEMA.to_string(),
        base_oid: request.base_oid.clone(),
        head_oid: request.head_oid.clone(),
        mode: "selected".to_string(),
        everything_because: Vec::new(),
        map: MapSeen {
            path: request.map_path.clone(),
            read_from: request.base_oid.clone(),
            present: false,
            boundaries: 0,
        },
        changed: Vec::new(),
        changed_left_out: 0,
        boundaries_fired: Vec::new(),
        reach: Vec::new(),
        tests: Tests::default(),
        checks: Vec::new(),
        graph_walked: false,
        items_visited: 0,
        elapsed_ms: 0,
    };
    let mut causes: Vec<Cause> = Vec::new();
    if let Some(why) = &request.force_full {
        causes.push(cause("forced_full_run", why.clone()));
    }
    if base.id == head.id || gitlib::merge_base(repo, base.id, head.id)? == Some(head.id) {
        causes.push(cause(
            "head_is_on_base",
            "the commit is the base or an ancestor of it, so there is no change to select from",
        ));
    }

    // The map, from the base commit only.
    let mut boundaries: Vec<Boundary> = Vec::new();
    match gitlib::tree_lookup(repo, base.tree, &request.map_path)? {
        None => {}
        Some(entry) => {
            t.map.present = true;
            let read = gitlib::read_blob(repo, entry.id)
                .map_err(|e| e.to_string())
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string()))
                .and_then(|text| parse_map(&text));
            match read {
                Ok(found) => {
                    t.map.boundaries = found.len();
                    boundaries = found;
                }
                Err(why) => causes.push(cause(
                    "boundary_map_unreadable",
                    format!("{} of the base commit: {why}", request.map_path),
                )),
            }
        }
    }

    // Every changed path gets one rule.
    let changes = gitlib::diff_trees(repo, base.tree, head.tree)?;
    let mut fired: BTreeMap<String, Fired> = BTreeMap::new();
    let mut placed: BTreeSet<String> = BTreeSet::new();
    let mut documents: Vec<usize> = Vec::new();
    let mut rust_files = 0usize;
    for change in &changes {
        let path = change.path.as_str();
        let from = match &change.kind {
            ChangeKind::Renamed { from } => Some(from.as_str()),
            _ => None,
        };
        let names = |p: &str| -> Vec<&Boundary> {
            boundaries
                .iter()
                .filter(|b| b.when.iter().any(|g| glob_matches(g, p)))
                .collect()
        };
        let mut row = ChangedPath {
            path: path.to_string(),
            kind: kind_word(&change.kind).to_string(),
            placed_by: "not-placed".to_string(),
            items: Vec::new(),
            boundaries: Vec::new(),
            note: String::new(),
        };
        let modified = change.kind == ChangeKind::Modified;
        if path == request.map_path || from == Some(request.map_path.as_str()) {
            row.note = "the boundary map itself changed".to_string();
            causes.push(cause(
                "boundary_map_changed",
                format!(
                    "{path} changed. The map is read from the base commit, and a change to it is checked by a \
                     full run"
                ),
            ));
        } else if is_build_input(path) || from.is_some_and(is_build_input) {
            row.note = "a file that tells cargo or the compiler what to build".to_string();
            causes.push(cause(
                "build_input_changed",
                format!("{path} tells cargo or the compiler what to build, and no boundary can place it"),
            ));
        } else if path.ends_with(".rs") || from.is_some_and(|f| f.ends_with(".rs")) {
            if modified {
                rust_files += 1;
                row.placed_by = "rust-items".to_string();
            } else {
                row.note = "a new or missing module changes what names resolve to".to_string();
                causes.push(cause(
                    "rust_file_added_removed_renamed",
                    format!("file added, removed or renamed: {path}"),
                ));
            }
        } else {
            let mut matched = names(path);
            matched.extend(from.into_iter().flat_map(names));
            if !matched.is_empty() {
                row.placed_by = "boundary".to_string();
                for b in matched {
                    if !row.boundaries.contains(&b.name) {
                        row.boundaries.push(b.name.clone());
                    }
                    let f = fired.entry(b.name.clone()).or_insert_with(|| Fired {
                        name: b.name.clone(),
                        matched: Vec::new(),
                        walk_from: b.walk_from.clone(),
                    });
                    if !f.matched.iter().any(|m| m == path) {
                        f.matched.push(path.to_string());
                    }
                }
                row.note = format!(
                    "the map says to walk from the entry points of {}",
                    row.boundaries.join(", ")
                );
                placed.insert(path.to_string());
            } else if path.ends_with(".md") {
                // Placed below, once the head's files are on disk: a document a Rust file embeds is not one.
                row.placed_by = "document".to_string();
                documents.push(t.changed.len());
                placed.insert(path.to_string());
            } else {
                row.note =
                    "no boundary of the map names it, and no rule of Sharp places it".to_string();
                causes.push(cause(
                    "unmapped_file_changed",
                    format!(
                        "non-Rust file changed: {path}. No boundary of {} in the base commit names it",
                        request.map_path
                    ),
                ));
            }
        }
        if t.changed.len() < MAX_LISTED {
            t.changed.push(row);
        } else {
            t.changed_left_out += 1;
        }
    }
    t.boundaries_fired = fired.into_values().collect();

    let selectable = request
        .checks
        .iter()
        .any(|(_, kind)| kind == KIND_RUST_TESTS);
    let needs_disk = causes.is_empty()
        && selectable
        && (rust_files > 0 || !t.boundaries_fired.is_empty() || !documents.is_empty());
    let mut no_graph_reason = String::new();
    let mut asked_walk = false;
    if needs_disk {
        // The head's files, in a directory of Sharp's own. The caller keeps no working tree.
        let holder;
        let dir = match &request.scratch {
            Some(dir) => dir.clone(),
            None => {
                holder = tempfile::Builder::new()
                    .prefix("sharp-ci-trace-")
                    .tempdir()
                    .map_err(SharpError::Io)?;
                holder.path().join("tree")
            }
        };
        gitlib::checkout_tree(repo, head.tree, &dir)?;
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        t.tests.in_tree_by_text_scan = Some(count_tests(&dir));
        for at in &documents {
            let row = &mut t.changed[*at];
            let name = row.path.rsplit('/').next().unwrap_or_default().to_string();
            match symbol_graph::embedded_by(&dir, &name) {
                Some(reader) => {
                    row.placed_by = "not-placed".to_string();
                    row.note = format!("an include in {reader} names a file of this name");
                    causes.push(cause(
                        "embedded_document_changed",
                        format!(
                            "embedded document changed: {} (named by an include in {reader})",
                            row.path
                        ),
                    ));
                }
                None => {
                    row.note = "a document no Rust file embeds reaches no Rust test".to_string();
                }
            }
        }
        let walk = rust_files > 0 || !t.boundaries_fired.is_empty();
        if causes.is_empty() && walk {
            if !dir.join("Cargo.toml").is_file() {
                causes.push(cause(
                    "no_cargo_workspace_at_root",
                    "the commit has no Cargo.toml at its root, so there is no Rust program to walk",
                ));
            } else {
                match cargo_metadata(&dir, deadline) {
                    Err(why) => causes.push(cause(cause_of_walk(&why), why)),
                    Ok(metadata) => {
                        let mut entry_points = Vec::new();
                        for f in &t.boundaries_fired {
                            for text in &f.walk_from {
                                let (file, item) = entry_point(text).expect("checked by parse_map");
                                entry_points.push(EntryPoint {
                                    label: format!("boundary {}: {text}", f.name),
                                    file: file.to_string(),
                                    item: item.to_string(),
                                });
                            }
                        }
                        let opts = SelectOptions {
                            base: request.base_oid.clone(),
                            head: request.head_oid.clone(),
                            metadata,
                            include_trait_impls: true,
                            max_nodes: 5000,
                            rust_analyzer_path: None,
                            timeout_ms: 120_000,
                            forge: Some(ForgeSelect {
                                work: dir.clone(),
                                placed: placed.clone(),
                                entry_points,
                                deadline: Some(deadline),
                            }),
                        };
                        let sel = symbol_graph::select(repo, &opts);
                        asked_walk = true;
                        // rust-analyzer starts only when a file is a change by meaning, or a boundary fired.
                        t.graph_walked = sel.items_visited > 0;
                        t.items_visited = sel.items_visited;
                        for row in t.changed.iter_mut().filter(|r| r.placed_by == "rust-items") {
                            if sel.equal_by_meaning.contains(&row.path) {
                                row.placed_by = "equal-by-meaning".to_string();
                                row.note =
                                    "only whitespace or plain comments differ, so it is no change \
                                            (taxonomy A7)"
                                        .to_string();
                                continue;
                            }
                            row.items = sel
                                .changed_items
                                .iter()
                                .filter(|i| i.file == row.path)
                                .map(|i| format!("{}: {}", i.item, i.change))
                                .take(MAX_LISTED)
                                .collect();
                            row.note = "the walk starts at each changed item".to_string();
                        }
                        if sel.fallback {
                            let why = sel.fallback_reason.unwrap_or_default();
                            causes.push(cause(cause_of_walk(&why), why));
                        } else {
                            t.reach = sel.reach;
                            t.tests.selected = sel.selected_tests;
                            t.tests.cargo_test_args = sel.cargo_test_args;
                            t.tests.doctests = sel.doctests;
                            if sel.doctests {
                                t.tests
                                    .cargo_test_args
                                    .push(vec!["--doc".to_string(), "--workspace".to_string()]);
                            }
                        }
                    }
                }
            }
        } else if causes.is_empty() {
            no_graph_reason =
                "only documents changed, and no Rust file embeds one of them".to_string();
        }
    } else if causes.is_empty() && selectable {
        no_graph_reason = "no file differs between the two commits' trees".to_string();
    }

    if !causes.is_empty() {
        t.mode = "everything".to_string();
        t.reach.clear();
        t.tests.selected.clear();
        t.tests.cargo_test_args.clear();
        t.tests.doctests = false;
    }
    t.everything_because = causes;
    let first = t.everything_because.first().cloned();
    let picked = t.tests.selected.len();
    let only_equal = asked_walk
        && picked == 0
        && t.changed
            .iter()
            .all(|r| matches!(r.placed_by.as_str(), "equal-by-meaning" | "document"));
    for (id, kind) in &request.checks {
        let (run, reason) = match (&first, kind.as_str()) {
            (Some(c), _) => ("everything", format!("{}: {}", c.cause, c.detail)),
            (None, KIND_COMMAND) => (
                "always",
                "a command has no graph, so it runs whatever changed".to_string(),
            ),
            (None, _) if picked > 0 || t.tests.doctests => (
                "selected",
                format!(
                    "{picked} test(s) reach what changed{}",
                    if t.tests.doctests {
                        ", and doc tests can reach it"
                    } else {
                        ""
                    }
                ),
            ),
            (None, _) if !no_graph_reason.is_empty() => ("not_reached", no_graph_reason.clone()),
            (None, _) if only_equal => (
                "not_reached",
                "the change is whitespace or plain comments only, so it reaches nothing"
                    .to_string(),
            ),
            (None, _) => ("not_reached", "no test reaches what changed".to_string()),
        };
        t.checks.push(CheckDecision {
            id: id.clone(),
            kind: kind.clone(),
            run: run.to_string(),
            reason,
        });
    }
    t.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(t)
}

// ── The verb ─────────────────────────────────────────────────────────────────

pub fn command() -> Command {
    Command::new("ci-trace")
        .about(
            "What a pushed commit changed against trunk, what each change reaches, and which checks must run. \
             Works on a bare repository",
        )
        .arg(
            Arg::new("base")
                .long("base")
                .required(true)
                .value_name("OID")
                .help("The trunk commit, as a full object id. The boundary map is read from it"),
        )
        .arg(
            Arg::new("head")
                .long("head")
                .required(true)
                .value_name("OID")
                .help("The candidate commit, as a full object id"),
        )
        .arg(
            Arg::new("map")
                .long("map")
                .default_value(MAP_PATH)
                .value_name("PATH")
                .help("The boundary map's path in the base commit"),
        )
        .arg(
            Arg::new("force-full")
                .long("force-full")
                .value_name("WHY")
                .help("Run everything, and say this as the cause"),
        )
        .arg(
            Arg::new("check")
                .long("check")
                .action(ArgAction::Append)
                .value_name("ID=KIND")
                .help("One check of the run, in order. KIND is `rust-tests` or `command`"),
        )
        .arg(
            Arg::new("scratch")
                .long("scratch")
                .value_name("DIR")
                .help("An empty or missing directory for the head's files; default: a temporary one"),
        )
        .arg(
            Arg::new("time-limit-secs")
                .long("time-limit-secs")
                .default_value("300")
                .value_parser(clap::value_parser!(u64))
                .help("Give up and run everything after this many seconds"),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let text = |name: &str| matches.get_one::<String>(name).cloned();
    let mut checks = Vec::new();
    for check in matches.get_many::<String>("check").into_iter().flatten() {
        let Some((id, kind)) = check.split_once('=') else {
            return Err(SharpError::Usage(format!("--check {check} is not ID=KIND")));
        };
        checks.push((id.to_string(), kind.to_string()));
    }
    let request = TraceRequest {
        base_oid: text("base").unwrap_or_default(),
        head_oid: text("head").unwrap_or_default(),
        map_path: text("map").unwrap_or_else(|| MAP_PATH.to_string()),
        force_full: text("force-full"),
        checks,
        scratch: text("scratch").map(PathBuf::from),
        time_limit: Duration::from_secs(
            *matches.get_one::<u64>("time-limit-secs").expect("default"),
        ),
    };
    serde_json::to_value(trace(repo, &request)?).map_err(|e| SharpError::Protocol(e.to_string()))
}
