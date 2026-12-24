//! Symbol-level test selection for merge runs (`ci-merge-runs-select-by-symbol-graph`).
//!
//! The verb is `docs/git-backed-design.md` §10. The contract is the
//! repository's `docs/engineering-strategy.md`, "Symbol-level merge runs".
//! Level two of CI selection (`ci/affected-packages.py`) runs every test of a
//! changed crate and of every crate that depends on it. This module narrows
//! that set to the tests that reach a changed item. It drives rust-analyzer
//! over LSP through [`RustAnalyzerClient`], the client Sharp's Tier-1 merge
//! uses (`crate::semantic_merge`).
//!
//! # How it chooses
//!
//! 1. **The diff.** The changed files are the tree diff from `--base` to
//!    `--head` ([`gitlib::diff_trees`]). The old text of a file is its blob at
//!    the base. The new text is its blob at the head, which must equal the
//!    working tree, because rust-analyzer reads the working tree.
//! 2. **The changed items.** rust-analyzer's `textDocument/documentSymbol`
//!    lists the items of the old and the new text. Items are matched by their
//!    path inside the file (`impl Greeter for English::greet`), and only items
//!    whose text differs are changed. Text outside every item (a `use`, a `mod`
//!    line, an item-level macro call) is compared too. [`classify`] decides,
//!    item by item, whether the change can be placed exactly.
//! 3. **The reach.** From each changed item, `textDocument/references` finds
//!    every use, across crates and through re-exports, and the innermost item
//!    that holds each use becomes the next item to follow. A use inside a
//!    `use` item is an import: a plain one is already followed by
//!    rust-analyzer, and a renamed one (`pub use a::f as g`) is followed by
//!    asking `textDocument/definition` at every word `g` in the workspace,
//!    since rust-analyzer does not list uses through a rename. A trait method and
//!    its implementations are joined by trait-impl edges: a reference that is
//!    an implementation's own name, `textDocument/declaration` from an
//!    implementation to the trait's item (a call through `dyn Trait` or a
//!    generic names the trait's item, never the implementation), and
//!    `textDocument/implementation` from a trait item to its implementations.
//!    An item marked `#[test]` or `#[tokio::test]` is a selected test, and the
//!    walk stops there.
//! 4. **The test names.** Each selected test is named the way `cargo test`
//!    prints it: its package, the source file of its target as the run log
//!    shows it (`src/lib.rs`, `tests/flow.rs`), and its module path. The
//!    record also carries the `cargo test` arguments that run exactly those
//!    tests.
//!
//! # Fail closed
//!
//! Any change it cannot place exactly ends the selection with
//! `fallback: true` and a reason, and the package-graph set stands: a macro
//! definition, `build.rs`, a `cfg` change, an `include_str!`, `include_bytes!`
//! or `include!` change, a generic or trait signature change, a public API
//! change (the signature of a `pub` item, or a `pub` item added or removed), a
//! type definition, a change outside every item, an added, removed or renamed
//! file, a file that is not Rust (TypeScript included: the tsserver bridge is
//! not used for selection), a proc-macro crate, a reference outside every
//! item, an item with no use at all (a macro, a path in a string or FFI may
//! reach it), a reach larger than `--max-nodes`, a workspace rust-analyzer
//! loads with health other than `ok` (without `rust-src` it cannot expand
//! `assert_eq!`), and any rust-analyzer error.
//!
//! # Doctests
//!
//! rust-analyzer does not index code inside doc comments. When a changed or
//! reached item is `pub`, or a doc comment changed, the record says
//! `doctests: true`, and the CI side adds the doctests of every package in
//! the package selection.
//!
//! rust-analyzer starts with build scripts, proc-macro expansion, `cargo
//! check` and cache priming turned off, so it compiles nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{Arg, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::SharpError;
use crate::gitlib::{self, ChangeKind, Repo};
use crate::rust_analyzer_client::{RustAnalyzerClient, RustAnalyzerClientOptions};

// ── LSP symbol kinds rust-analyzer reports ──────────────────────────────────

const K_MODULE: u32 = 2;
const K_CLASS: u32 = 5;
const K_METHOD: u32 = 6;
const K_FIELD: u32 = 8;
const K_ENUM: u32 = 10;
const K_INTERFACE: u32 = 11;
const K_FUNCTION: u32 = 12;
const K_CONSTANT: u32 = 14;
const K_OBJECT: u32 = 19;
const K_ENUM_MEMBER: u32 = 22;
const K_STRUCT: u32 = 23;
const K_TYPE_PARAMETER: u32 = 26;

// ── Output ───────────────────────────────────────────────────────────────────

/// What symbol-level selection chose for a diff. The verb prints it as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SymbolSelection {
    /// Always `shadow`: the selection is recorded beside the package
    /// selection and never decides what runs.
    pub mode: String,
    /// The package-graph set stands, for `fallback_reason`.
    pub fallback: bool,
    /// Why the change could not be placed exactly.
    pub fallback_reason: Option<String>,
    /// Whether trait-impl edges were followed (`--drop-trait-impls` turns them
    /// off, for the defeat run).
    pub trait_impl_edges: bool,
    /// The items whose text changed.
    pub changed_items: Vec<ChangedItem>,
    /// The selected tests, by id (`<package>/<target source>::<test path>`).
    pub selected_tests: Vec<String>,
    /// The selected tests with their cargo coordinates.
    pub tests: Vec<SelectedTest>,
    /// The packages that hold a selected test.
    pub selected_packages: Vec<String>,
    /// Doctests can reach the change (see the module docs).
    pub doctests: bool,
    /// The `cargo test` argument lists that run exactly the selected tests.
    pub cargo_test_args: Vec<Vec<String>>,
    /// How many items the walk visited.
    pub items_visited: usize,
    /// Wall time of the selection.
    pub elapsed_ms: u64,
    /// What each starting point reached, for `crate::ci_trace`. The shadow verb leaves it empty, and an empty list
    /// is left out of the JSON.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reach: Vec<Reach>,
    /// Changed Rust files whose two texts are equal by meaning, so they are no change (`crate::ci_trace` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub equal_by_meaning: Vec<String>,
}

/// The tests one starting point of the walk reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reach {
    /// The starting point: `<file>::<item>` for a changed item, or the label of a boundary's entry point.
    pub from: String,
    /// The ids of the tests it reached, sorted.
    pub tests: Vec<String>,
}

// Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md).
// Intent: `crate::ci_trace` asks the same walk for a pushed commit, with the caller's own files placed, entry
//         points a boundary map names, and a record of what each starting point reached.
// Approach: one optional member of `SelectOptions`. With `None` the shadow verb is what it was, byte for byte.
// Status: implemented, compile only. Ran on the forge demo, no test.
/// What [`crate::ci_trace`] asks of the walk beyond the shadow verb.
#[derive(Debug, Clone, Default)]
pub struct ForgeSelect {
    /// The directory that holds the head's files. The shadow verb reads the repository's working tree.
    pub work: PathBuf,
    /// Changed paths the caller placed by a rule of its own. They are not judged here.
    pub placed: BTreeSet<String>,
    /// Items to walk from beside the changed ones.
    pub entry_points: Vec<EntryPoint>,
    /// The walk gives up, with a fallback, at this instant.
    pub deadline: Option<Instant>,
}

/// One item a boundary map names as a place to walk from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPoint {
    /// What the trace calls it.
    pub label: String,
    /// The file, relative to the repository root.
    pub file: String,
    /// The item's path inside the file, as [`FlatItem::key`] names it.
    pub item: String,
}

/// One item whose text changed between the base and the head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedItem {
    /// The file, relative to the workspace root.
    pub file: String,
    /// The item's path inside the file.
    pub item: String,
    /// `body`, `signature`, `docs`, `added` or `removed`.
    pub change: String,
}

/// A selected test with what `cargo test` needs to run it alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedTest {
    /// `<package>/<target source>::<test path>`.
    pub id: String,
    /// The Cargo package.
    pub package: String,
    /// `lib`, `bin` or `test`.
    pub target_kind: String,
    /// The target's name.
    pub target: String,
    /// The target's root source file relative to the package, as `cargo test`
    /// prints it after `Running`.
    pub target_src: String,
    /// The test's path inside its target, as `cargo test` prints it.
    pub path: String,
}

/// Options for [`select`].
#[derive(Debug, Clone)]
pub struct SelectOptions {
    /// The revision the change is measured from (the merge base).
    pub base: String,
    /// The revision under test.
    pub head: String,
    /// `cargo metadata --format-version 1` output for the workspace.
    pub metadata: Value,
    /// Follow trait-impl edges. Off only for the defeat run.
    pub include_trait_impls: bool,
    /// The most items the walk may visit before it falls back.
    pub max_nodes: usize,
    /// Path to `rust-analyzer`; `None` searches `PATH` and rustup.
    pub rust_analyzer_path: Option<PathBuf>,
    /// Timeout for each rust-analyzer request.
    pub timeout_ms: u64,
    /// `None` for the shadow verb. `Some` for [`crate::ci_trace`].
    pub forge: Option<ForgeSelect>,
}

// ── Symbols ──────────────────────────────────────────────────────────────────

/// A 0-based LSP position (UTF-16 character offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pos {
    pub line: u32,
    pub character: u32,
}

/// An LSP range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: Pos,
    pub end: Pos,
}

impl Span {
    fn contains(&self, p: Pos) -> bool {
        self.start <= p && p <= self.end
    }

    fn size(&self) -> (u32, u32) {
        let lines = self.end.line - self.start.line;
        let chars = if lines == 0 {
            self.end.character.saturating_sub(self.start.character)
        } else {
            self.end.character
        };
        (lines, chars)
    }
}

/// One `DocumentSymbol`, as rust-analyzer reports it.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    pub kind: u32,
    pub range: Span,
    pub selection: Span,
    pub children: Vec<Symbol>,
}

fn parse_pos(v: &Value) -> Option<Pos> {
    Some(Pos {
        line: v.get("line")?.as_u64()? as u32,
        character: v.get("character")?.as_u64()? as u32,
    })
}

fn parse_span(v: &Value) -> Option<Span> {
    Some(Span {
        start: parse_pos(v.get("start")?)?,
        end: parse_pos(v.get("end")?)?,
    })
}

/// Parse a hierarchical `textDocument/documentSymbol` result.
pub fn parse_symbols(v: &Value) -> Result<Vec<Symbol>, String> {
    let Some(arr) = v.as_array() else {
        return Err(format!("documentSymbol returned {v}, not a list"));
    };
    arr.iter()
        .map(|s| {
            let name = s.get("name").and_then(Value::as_str).unwrap_or_default();
            let kind = s.get("kind").and_then(Value::as_u64).unwrap_or(0) as u32;
            let range = s.get("range").and_then(parse_span);
            let selection = s.get("selectionRange").and_then(parse_span);
            let (Some(range), Some(selection)) = (range, selection) else {
                return Err(format!(
                    "documentSymbol entry without a range (flat SymbolInformation?): {s}"
                ));
            };
            let children = match s.get("children") {
                Some(c) if !c.is_null() => parse_symbols(c)?,
                _ => Vec::new(),
            };
            Ok(Symbol {
                name: name.to_string(),
                kind,
                range,
                selection,
                children,
            })
        })
        .collect()
}

/// An item flattened out of the symbol tree, with its context.
#[derive(Debug, Clone)]
pub struct FlatItem {
    /// Path inside the file, `::`-joined, with `#n` for a repeated name.
    pub key: String,
    pub name: String,
    pub kind: u32,
    pub range: Span,
    pub selection: Span,
    /// The enclosing symbol's kind and name, if any.
    pub parent_kind: Option<u32>,
    pub parent_name: Option<String>,
    /// Names of the enclosing inline modules, outermost first.
    pub modules: Vec<String>,
    /// A module, trait or impl block with items inside: compared by the text
    /// outside its children.
    pub container: bool,
    /// The child ranges of a container.
    pub child_ranges: Vec<Span>,
}

fn is_container(s: &Symbol) -> bool {
    matches!(s.kind, K_MODULE | K_INTERFACE | K_OBJECT)
}

/// Flatten the symbol tree. Struct fields and enum members stay inside their
/// type, which is one item.
pub fn flatten(symbols: &[Symbol]) -> Vec<FlatItem> {
    fn walk(
        syms: &[Symbol],
        prefix: &str,
        parent: Option<&Symbol>,
        modules: &[String],
        out: &mut Vec<FlatItem>,
    ) {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for s in syms {
            if matches!(s.kind, K_FIELD | K_ENUM_MEMBER) {
                continue;
            }
            let n = seen.entry(s.name.clone()).or_insert(0);
            *n += 1;
            let local = if *n == 1 {
                s.name.clone()
            } else {
                format!("{}#{}", s.name, n)
            };
            let key = if prefix.is_empty() {
                local
            } else {
                format!("{prefix}::{local}")
            };
            let container = is_container(s);
            out.push(FlatItem {
                key: key.clone(),
                name: s.name.clone(),
                kind: s.kind,
                range: s.range,
                selection: s.selection,
                parent_kind: parent.map(|p| p.kind),
                parent_name: parent.map(|p| p.name.clone()),
                modules: modules.to_vec(),
                container,
                child_ranges: if container {
                    s.children
                        .iter()
                        .filter(|c| !matches!(c.kind, K_FIELD | K_ENUM_MEMBER))
                        .map(|c| c.range)
                        .collect()
                } else {
                    Vec::new()
                },
            });
            if container {
                let mut inner = modules.to_vec();
                if s.kind == K_MODULE {
                    inner.push(s.name.clone());
                }
                walk(&s.children, &key, Some(s), &inner, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(symbols, "", None, &[], &mut out);
    out
}

// ── Text helpers ─────────────────────────────────────────────────────────────

/// Byte offset of an LSP position in `text` (UTF-16 columns), clamped.
pub fn offset(text: &str, p: Pos) -> usize {
    let mut line_start = 0usize;
    for _ in 0..p.line {
        match text[line_start..].find('\n') {
            Some(i) => line_start += i + 1,
            None => return text.len(),
        }
    }
    let line_end = text[line_start..]
        .find('\n')
        .map(|i| line_start + i)
        .unwrap_or(text.len());
    let mut units = 0u32;
    for (i, ch) in text[line_start..line_end].char_indices() {
        if units >= p.character {
            return line_start + i;
        }
        units += ch.len_utf16() as u32;
    }
    line_end
}

fn slice(text: &str, s: Span) -> &str {
    let a = offset(text, s.start);
    let b = offset(text, s.end).max(a);
    &text[a..b]
}

/// The text of `outer` with every range in `holes` cut out, normalised:
/// comment lines and all whitespace dropped. Two versions whose residue is
/// equal differ only inside their items.
pub fn residue(text: &str, outer: Option<Span>, holes: &[Span]) -> String {
    let (start, end) = match outer {
        Some(s) => (offset(text, s.start), offset(text, s.end)),
        None => (0, text.len()),
    };
    let mut cuts: Vec<(usize, usize)> = holes
        .iter()
        .map(|h| (offset(text, h.start), offset(text, h.end)))
        .collect();
    cuts.sort();
    let mut kept = String::new();
    let mut at = start;
    for (a, b) in cuts {
        if a > at && a <= end {
            kept.push_str(&text[at..a]);
        }
        kept.push('\u{1}');
        at = at.max(b);
    }
    if at < end {
        kept.push_str(&text[at..end]);
    }
    normalise(&kept)
}

fn normalise(s: &str) -> String {
    s.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect()
}

/// An item's text split into doc comment lines, attribute lines, the header
/// (up to the body) and the body.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub docs: Vec<String>,
    pub attrs: Vec<String>,
    pub header: String,
    pub body: String,
}

/// Split an item's text. For a function the header ends at the first `{`,
/// for a const or static at the first `=`.
pub fn split_item(text: &str, kind: u32) -> Parts {
    let mut parts = Parts::default();
    let mut rest_at = text.len();
    let mut depth: i32 = 0;
    let mut in_attr = false;
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if in_attr {
            parts.attrs.push(t.to_string());
            depth += bracket_delta(t);
            if depth <= 0 {
                in_attr = false;
            }
        } else if t.starts_with("///") || t.starts_with("//!") || t.starts_with("#[doc") {
            parts.docs.push(t.to_string());
        } else if t.starts_with("#[") || t.starts_with("#![") {
            parts.attrs.push(t.to_string());
            depth = bracket_delta(t);
            in_attr = depth > 0;
        } else if t.starts_with("//") || t.is_empty() {
        } else {
            rest_at = pos;
            break;
        }
        pos += line.len();
    }
    let rest = &text[rest_at.min(text.len())..];
    let stop = if kind == K_CONSTANT {
        rest.find('=')
    } else {
        rest.find('{')
    };
    match stop {
        Some(i) => {
            parts.header = normalise(&rest[..i]);
            parts.body = rest[i..].to_string();
        }
        None => parts.header = normalise(rest),
    }
    parts
}

fn bracket_delta(s: &str) -> i32 {
    s.chars().fold(0, |d, c| match c {
        '[' => d + 1,
        ']' => d - 1,
        _ => d,
    })
}

/// `pub` with no restriction: part of a crate's public API. `pub(crate)`,
/// `pub(super)` and `pub(in ..)` are not.
pub fn is_pub(header: &str) -> bool {
    let h = header.trim_start();
    // `header` is normalised (no whitespace), so `pub fn` reads `pubfn`.
    h.starts_with("pub") && !h.starts_with("pub(")
}

fn is_test_attr(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("#[test]") || t.starts_with("#[tokio::test")
}

/// The item's attributes mark it as a test.
pub fn is_test(text: &str) -> bool {
    split_item(text, K_FUNCTION)
        .attrs
        .iter()
        .any(|a| is_test_attr(a))
}

fn lines_with(text: &str, needles: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| needles.iter().any(|n| l.contains(n)))
        .map(String::from)
        .collect();
    v.sort();
    v
}

fn kind_label(kind: u32) -> &'static str {
    match kind {
        K_MODULE => "mod",
        K_INTERFACE => "trait",
        K_OBJECT => "impl",
        K_METHOD | K_FUNCTION => "fn",
        K_CONSTANT => "const",
        K_STRUCT | K_CLASS => "struct",
        K_ENUM => "enum",
        K_TYPE_PARAMETER => "type",
        _ => "item",
    }
}

fn in_trait_context(it: &FlatItem) -> bool {
    it.parent_kind == Some(K_INTERFACE)
        || (it.parent_kind == Some(K_OBJECT)
            && it
                .parent_name
                .as_deref()
                .is_some_and(|n| n.contains(" for ")))
}

fn is_fn(kind: u32) -> bool {
    matches!(kind, K_METHOD | K_FUNCTION)
}

// ── Classification ───────────────────────────────────────────────────────────

/// What [`classify`] found in one file.
#[derive(Debug, Default)]
pub struct FileChanges {
    pub items: Vec<ChangedItem>,
    /// Keys (in the new text) of the items the walk starts from.
    pub seeds: Vec<String>,
    /// A changed item is `pub` or a doc comment changed.
    pub doctests: bool,
}

/// Compare the old and the new text of one Rust file, item by item. `Err` is
/// the reason the change cannot be placed exactly.
pub fn classify(
    path: &str,
    old_text: &str,
    old_syms: &[Symbol],
    new_text: &str,
    new_syms: &[Symbol],
) -> Result<FileChanges, String> {
    let mut out = FileChanges::default();
    if old_text == new_text {
        return Ok(out);
    }
    let top = |syms: &[Symbol]| syms.iter().map(|s| s.range).collect::<Vec<_>>();
    if residue(old_text, None, &top(old_syms)) != residue(new_text, None, &top(new_syms)) {
        return Err(format!(
            "change outside any item in {path} (a use, mod, attribute or item-level macro call)"
        ));
    }
    if lines_with(old_text, &["//!"]) != lines_with(new_text, &["//!"]) {
        out.doctests = true;
    }
    let old = flatten(old_syms);
    let new = flatten(new_syms);
    let old_by: BTreeMap<&str, &FlatItem> = old.iter().map(|i| (i.key.as_str(), i)).collect();
    let new_by: BTreeMap<&str, &FlatItem> = new.iter().map(|i| (i.key.as_str(), i)).collect();
    let keys: BTreeSet<&str> = old_by.keys().chain(new_by.keys()).copied().collect();
    for key in keys {
        match (old_by.get(key), new_by.get(key)) {
            (Some(o), Some(n)) => {
                let (ot, nt) = (slice(old_text, o.range), slice(new_text, n.range));
                if o.container || n.container {
                    if o.container != n.container || o.kind != n.kind {
                        return Err(format!("{key} in {path} changed kind"));
                    }
                    if residue(old_text, Some(o.range), &o.child_ranges)
                        != residue(new_text, Some(n.range), &n.child_ranges)
                    {
                        return Err(match n.kind {
                            K_OBJECT => format!(
                                "generic or trait signature change: the header of `{}` in {path}",
                                n.name
                            ),
                            K_INTERFACE => {
                                format!("trait signature change: trait `{}` in {path}", n.name)
                            }
                            _ => format!("change outside any item in mod `{}` in {path}", n.name),
                        });
                    }
                    continue;
                }
                if ot == nt {
                    continue;
                }
                let change = classify_item(path, n, ot, nt)?;
                let (op, np) = (split_item(ot, o.kind), split_item(nt, n.kind));
                if op.docs != np.docs || is_pub(&np.header) {
                    out.doctests = true;
                }
                if change != "docs" {
                    out.seeds.push(key.to_string());
                }
                out.items.push(ChangedItem {
                    file: path.to_string(),
                    item: key.to_string(),
                    change,
                });
            }
            (Some(it), None) | (None, Some(it)) => {
                let added = new_by.contains_key(key);
                let text = if added {
                    slice(new_text, it.range)
                } else {
                    slice(old_text, it.range)
                };
                let verb = if added { "added" } else { "removed" };
                if text.contains("macro_rules!") {
                    return Err(format!("macro change: `{}` {verb} in {path}", it.name));
                }
                if it.container {
                    // Its children are listed too, and a whole new or removed
                    // module, trait or impl changes what names resolve to.
                    return Err(format!(
                        "{} `{}` {verb} in {path}",
                        kind_label(it.kind),
                        it.name
                    ));
                }
                let parts = split_item(text, it.kind);
                if is_pub(&parts.header) {
                    return Err(format!(
                        "public API change: `pub` {} `{}` {verb} in {path}",
                        kind_label(it.kind),
                        it.name
                    ));
                }
                if !is_fn(it.kind) || in_trait_context(it) {
                    return Err(format!(
                        "{} `{}` {verb} in {path}",
                        kind_label(it.kind),
                        it.name
                    ));
                }
                if !lines_with(text, &["cfg(", "cfg!(", "cfg_attr("]).is_empty() {
                    return Err(format!("cfg change: `{}` {verb} in {path}", it.name));
                }
                // A private function added or removed: every caller changed
                // with it, or the head would not compile, so the callers are
                // the changed items. A new test is selected itself.
                if added {
                    out.seeds.push(key.to_string());
                }
                out.items.push(ChangedItem {
                    file: path.to_string(),
                    item: key.to_string(),
                    change: verb.to_string(),
                });
            }
            (None, None) => unreachable!(),
        }
    }
    Ok(out)
}

/// Classify a change to one item present in both texts. `Err` is a fallback.
fn classify_item(path: &str, it: &FlatItem, old: &str, new: &str) -> Result<String, String> {
    let name = &it.name;
    if old.contains("macro_rules!") || new.contains("macro_rules!") {
        return Err(format!("macro change: `{name}` in {path}"));
    }
    let cfg = ["cfg(", "cfg!(", "cfg_attr("];
    if lines_with(old, &cfg) != lines_with(new, &cfg) {
        return Err(format!("cfg change in `{name}` in {path}"));
    }
    let inc = ["include_str!", "include_bytes!", "include!("];
    if lines_with(old, &inc) != lines_with(new, &inc) {
        return Err(format!(
            "include_str!/include_bytes!/include! change in `{name}` in {path}"
        ));
    }
    if matches!(it.kind, K_STRUCT | K_CLASS | K_ENUM | K_TYPE_PARAMETER) {
        return Err(format!(
            "type definition change: {} `{name}` in {path}",
            kind_label(it.kind)
        ));
    }
    if !is_fn(it.kind) && it.kind != K_CONSTANT {
        return Err(format!(
            "{} `{name}` in {path} changed",
            kind_label(it.kind)
        ));
    }
    let (o, n) = (split_item(old, it.kind), split_item(new, it.kind));
    if o.attrs != n.attrs || o.header != n.header {
        if is_pub(&o.header) || is_pub(&n.header) {
            return Err(format!(
                "public API change: the signature of `pub` `{name}` in {path}"
            ));
        }
        if in_trait_context(it) {
            return Err(format!("trait signature change: `{name}` in {path}"));
        }
        // Generic parameters open before the parameter list; `impl Trait`
        // in an argument or the return type is generic too.
        let generic = |h: &str| {
            let params = h.find('(').unwrap_or(h.len());
            h[..params].contains('<') || h.contains("where") || h.contains("impl")
        };
        if generic(&o.header) || generic(&n.header) {
            return Err(format!("generic signature change: `{name}` in {path}"));
        }
        return Ok("signature".into());
    }
    if o.body == n.body {
        return Ok("docs".into());
    }
    Ok("body".into())
}

// ── Workspace layout ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Target {
    name: String,
    kinds: Vec<String>,
    src: PathBuf,
}

#[derive(Debug, Clone)]
struct Package {
    name: String,
    dir: PathBuf,
    targets: Vec<Target>,
}

#[derive(Debug, Clone)]
struct Layout {
    root: PathBuf,
    packages: Vec<Package>,
}

impl Layout {
    fn from_metadata(meta: &Value) -> Result<Self, String> {
        let root = meta
            .get("workspace_root")
            .and_then(Value::as_str)
            .ok_or("cargo metadata has no workspace_root")?;
        let members: HashSet<&str> = meta
            .get("workspace_members")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut packages = Vec::new();
        for p in meta
            .get("packages")
            .and_then(Value::as_array)
            .ok_or("cargo metadata has no packages")?
        {
            let id = p.get("id").and_then(Value::as_str).unwrap_or_default();
            if !members.contains(id) {
                continue;
            }
            let manifest = p
                .get("manifest_path")
                .and_then(Value::as_str)
                .ok_or("package without manifest_path")?;
            let targets = p
                .get("targets")
                .and_then(Value::as_array)
                .map(|ts| {
                    ts.iter()
                        .map(|t| Target {
                            name: t["name"].as_str().unwrap_or_default().to_string(),
                            kinds: t["kind"]
                                .as_array()
                                .map(|k| {
                                    k.iter()
                                        .filter_map(Value::as_str)
                                        .map(String::from)
                                        .collect()
                                })
                                .unwrap_or_default(),
                            src: PathBuf::from(t["src_path"].as_str().unwrap_or_default()),
                        })
                        .collect()
                })
                .unwrap_or_default();
            packages.push(Package {
                name: p["name"].as_str().unwrap_or_default().to_string(),
                dir: Path::new(manifest)
                    .parent()
                    .unwrap_or(Path::new("/"))
                    .to_path_buf(),
                targets,
            });
        }
        Ok(Self {
            root: PathBuf::from(root),
            packages,
        })
    }

    fn package_of(&self, file: &Path) -> Option<&Package> {
        self.packages
            .iter()
            .filter(|p| file.starts_with(&p.dir))
            .max_by_key(|p| p.dir.components().count())
    }

    /// The target that compiles `file`, and the module path of `file` in it.
    fn target_of<'a>(&self, pkg: &'a Package, file: &Path) -> Option<(&'a Target, Vec<String>)> {
        let mut best: Option<(&Target, usize, u8)> = None;
        for t in &pkg.targets {
            let rank = if t.kinds.iter().any(|k| k == "lib" || k == "proc-macro") {
                0
            } else if t.kinds.iter().any(|k| k == "bin") {
                1
            } else if t.kinds.iter().any(|k| k == "test") {
                2
            } else {
                continue;
            };
            let dir = t.src.parent()?;
            let exact = t.src == file;
            if !exact && !file.starts_with(dir) {
                continue;
            }
            let depth = if exact {
                usize::MAX
            } else {
                dir.components().count()
            };
            let better = match best {
                None => true,
                Some((_, d, r)) => depth > d || (depth == d && rank < r),
            };
            if better {
                best = Some((t, depth, rank));
            }
        }
        let (t, _, _) = best?;
        if t.src == file {
            return Some((t, Vec::new()));
        }
        let rel = file.strip_prefix(t.src.parent()?).ok()?;
        let mut mods: Vec<String> = rel
            .with_extension("")
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if mods.last().is_some_and(|m| m == "mod") {
            mods.pop();
        }
        Some((t, mods))
    }
}

// ── The walk ─────────────────────────────────────────────────────────────────

struct FileIndex {
    text: String,
    items: Vec<FlatItem>,
}

struct Walker<'a> {
    client: &'a mut RustAnalyzerClient,
    files: HashMap<PathBuf, FileIndex>,
    include_trait_impls: bool,
}

impl Walker<'_> {
    async fn symbols(&mut self, path: &Path) -> Result<Vec<Symbol>, String> {
        let v = self
            .client
            .request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": RustAnalyzerClient::uri(path) } }),
            )
            .await
            .map_err(|e| {
                format!(
                    "rust-analyzer error: documentSymbol {}: {e}",
                    path.display()
                )
            })?;
        if v.is_null() {
            return Err(format!(
                "rust-analyzer error: no symbols for {}",
                path.display()
            ));
        }
        parse_symbols(&v).map_err(|e| format!("rust-analyzer error: {e}"))
    }

    async fn index(&mut self, path: &Path) -> Result<&FileIndex, String> {
        if !self.files.contains_key(path) {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let items = flatten(&self.symbols(path).await?);
            self.files
                .insert(path.to_path_buf(), FileIndex { text, items });
        }
        Ok(&self.files[path])
    }

    async fn locations(&mut self, method: &str, at: &Node) -> Result<Vec<(PathBuf, Span)>, String> {
        let v = self
            .client
            .request(
                method,
                json!({
                    "textDocument": { "uri": RustAnalyzerClient::uri(&at.file) },
                    "position": { "line": at.pos.line, "character": at.pos.character },
                    "context": { "includeDeclaration": false }
                }),
            )
            .await
            .map_err(|e| format!("rust-analyzer error: {method}: {e}"))?;
        let list = match v {
            Value::Null => Vec::new(),
            Value::Array(a) => a,
            one @ Value::Object(_) => vec![one],
            other => return Err(format!("rust-analyzer error: {method} returned {other}")),
        };
        Ok(list
            .iter()
            .filter_map(|l| {
                // `Location` or `LocationLink`.
                let uri = l
                    .get("uri")
                    .or_else(|| l.get("targetUri"))
                    .and_then(Value::as_str)?;
                let range = l
                    .get("range")
                    .or_else(|| l.get("targetSelectionRange"))
                    .and_then(parse_span)?;
                Some((RustAnalyzerClient::path_of(uri), range))
            })
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Node {
    file: PathBuf,
    pos: Pos,
}

/// The innermost item holding `p`.
fn innermost(items: &[FlatItem], p: Pos) -> Option<&FlatItem> {
    items
        .iter()
        .filter(|i| i.range.contains(p))
        .min_by_key(|i| i.range.size())
}

/// `p` sits in a `use` item: an import or a re-export. A use through it names
/// the original item, so the walk finds it from there.
fn in_use_item(text: &str, p: Pos) -> bool {
    let at = offset(text, p);
    let before = &text[..at];
    let from = before.rfind([';', '}']).map(|i| i + 1).unwrap_or(0);
    // A `use` tree's own braces: step back over them.
    let mut stmt = &text[from..at];
    let mut start = from;
    while !stmt.trim_start().starts_with("use ") && !stmt.contains(" use ") {
        let Some(i) = text[..start.saturating_sub(1)].rfind([';', '}']) else {
            stmt = &text[..at];
            break;
        };
        if start - i > 4096 {
            return false;
        }
        start = i + 1;
        stmt = &text[start..at];
        if stmt.contains("fn ") || stmt.contains("impl ") {
            return false;
        }
    }
    let s = normalise(stmt);
    s.starts_with("use") || s.starts_with("pubuse") || (s.starts_with("pub(") && s.contains(")use"))
}

/// Read the base and head text of every changed file. `Err` is a fallback.
fn changed_files(
    repo: &Repo,
    base: &str,
    head: &str,
    root: &Path,
    work: &Path,
    forge: Option<&ForgeSelect>,
    equal_by_meaning: &mut Vec<String>,
) -> Result<Vec<(String, String, String)>, String> {
    let git = |e: SharpError| format!("git error: {e}");
    let bt = gitlib::resolve_tree(repo, base).map_err(git)?;
    let ht = gitlib::resolve_tree(repo, head).map_err(git)?;
    let mut out = Vec::new();
    for c in gitlib::diff_trees(repo, bt, ht).map_err(git)? {
        let path = c.path.clone();
        if forge.is_some_and(|f| f.placed.contains(&path)) {
            continue;
        }
        let abs = work.join(&path);
        let rel_ws = abs
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.clone());
        match c.kind {
            ChangeKind::Modified => {}
            _ => {
                return Err(format!(
                    "file added, removed or renamed: {path} (a new or missing module changes what names resolve to)"
                ))
            }
        }
        if !path.ends_with(".rs") {
            if path.ends_with(".ts") || path.ends_with(".tsx") || path.ends_with(".js") {
                return Err(format!(
                    "TypeScript change: {path} (the tsserver bridge is not used for test selection; the package set stands)"
                ));
            }
            if path.ends_with(".md") {
                let base_name = Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Some(reader) = embedded_by(root, &base_name) {
                    return Err(format!(
                        "embedded document changed: {path} (named by an include in {reader})"
                    ));
                }
                continue;
            }
            return Err(format!("non-Rust file changed: {path}"));
        }
        if Path::new(&path)
            .file_name()
            .is_some_and(|n| n == "build.rs")
        {
            return Err(format!("build.rs changed: {path}"));
        }
        let blob = |id: Option<gitlib::ObjectId>| -> Result<String, String> {
            let id = id.ok_or_else(|| format!("no blob for {path}"))?;
            let bytes = gitlib::read_blob(repo, id).map_err(git)?;
            String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8"))
        };
        let old = blob(c.old_id)?;
        let new = blob(c.new_id)?;
        let disk = std::fs::read_to_string(&abs)
            .map_err(|e| format!("cannot read {}: {e}", abs.display()))?;
        if disk != new {
            return Err(format!(
                "the working tree differs from {head} at {path}, and rust-analyzer reads the working tree"
            ));
        }
        // Taxonomy A7 (owner decision, 14 October 2026): a file whose two texts compile to one program is no
        // change. Any doubt of `meaning::same_rust` leaves the file to the item rules below.
        if forge.is_some() && old != new && crate::meaning::same_rust(&old, &new) == Ok(true) {
            equal_by_meaning.push(path);
            continue;
        }
        out.push((rel_ws, old, new));
    }
    Ok(out)
}

/// The name a `use` gives the item it imports, when the path ending at `end`
/// is followed by `as <name>`.
fn alias_after(text: &str, end: Pos) -> Option<String> {
    let rest = text[offset(text, end)..].trim_start();
    let rest = rest.strip_prefix("as")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let name: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty() && name != "_").then_some(name)
}

/// Every whole-word occurrence of `word` in the workspace's Rust files, as
/// LSP positions.
fn word_sites(root: &Path, word: &str) -> Vec<(PathBuf, Pos)> {
    let mut out = Vec::new();
    for file in rust_files(root) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        if !text.contains(word) {
            continue;
        }
        for (line_no, line) in text.lines().enumerate() {
            let mut from = 0;
            while let Some(i) = line[from..].find(word) {
                let at = from + i;
                let before = line[..at].chars().next_back();
                let after = line[at + word.len()..].chars().next();
                let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
                if !ident(before) && !ident(after) {
                    let character = line[..at].encode_utf16().count() as u32;
                    out.push((
                        file.clone(),
                        Pos {
                            line: line_no as u32,
                            character,
                        },
                    ));
                }
                from = at + word.len();
            }
        }
    }
    out
}

/// The Rust files under `root`, skipping build output and dependencies.
pub(crate) fn rust_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name();
            if p.is_dir() {
                if !matches!(name.to_str(), Some("target" | ".git" | "node_modules")) {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// The first Rust file under `root` whose `include_str!`, `include_bytes!` or
/// `include!` names `file_name`.
pub(crate) fn embedded_by(root: &Path, file_name: &str) -> Option<String> {
    rust_files(root).into_iter().find_map(|p| {
        let t = std::fs::read_to_string(&p).ok()?;
        t.lines()
            .any(|l| {
                (l.contains("include_str!")
                    || l.contains("include_bytes!")
                    || l.contains("include!("))
                    && l.contains(file_name)
            })
            .then(|| p.strip_prefix(root).unwrap_or(&p).display().to_string())
    })
}

/// Run the selection. A change it cannot place exactly returns
/// `fallback: true` with the reason, never an error.
pub fn select(repo: &Repo, opts: &SelectOptions) -> SymbolSelection {
    let started = Instant::now();
    let mut sel = SymbolSelection {
        mode: if opts.forge.is_some() {
            "forge".into()
        } else {
            "shadow".into()
        },
        trait_impl_edges: opts.include_trait_impls,
        ..Default::default()
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            sel.fallback = true;
            sel.fallback_reason = Some(format!("no async runtime: {e}"));
            return sel;
        }
    };
    if let Err(why) = rt.block_on(select_inner(repo, opts, &mut sel)) {
        sel.fallback = true;
        sel.fallback_reason = Some(why);
        sel.selected_tests.clear();
        sel.tests.clear();
        sel.selected_packages.clear();
        sel.cargo_test_args.clear();
        sel.reach.clear();
    }
    sel.elapsed_ms = started.elapsed().as_millis() as u64;
    sel
}

async fn select_inner(
    repo: &Repo,
    opts: &SelectOptions,
    sel: &mut SymbolSelection,
) -> Result<(), String> {
    let layout = Layout::from_metadata(&opts.metadata)?;
    let work = match &opts.forge {
        Some(forge) => forge.work.clone(),
        None => gitlib::work_dir(repo).ok_or("the repository has no working tree")?,
    };
    let work = std::fs::canonicalize(&work).unwrap_or(work);
    let root = std::fs::canonicalize(&layout.root).unwrap_or(layout.root.clone());
    let mut equal = Vec::new();
    let files = changed_files(
        repo,
        &opts.base,
        &opts.head,
        &root,
        &work,
        opts.forge.as_ref(),
        &mut equal,
    )?;
    sel.equal_by_meaning = equal;
    for (rel, _, _) in &files {
        let abs = root.join(rel);
        let Some(pkg) = layout.package_of(&abs) else {
            return Err(format!("{rel} is in no workspace package"));
        };
        if let Some((t, _)) = layout.target_of(pkg, &abs) {
            if t.kinds.iter().any(|k| k == "proc-macro") {
                return Err(format!("proc-macro crate changed: {} ({rel})", pkg.name));
            }
        }
    }
    if files.is_empty()
        && opts
            .forge
            .as_ref()
            .is_none_or(|f| f.entry_points.is_empty())
    {
        return Ok(());
    }

    let mut client = RustAnalyzerClient::new(RustAnalyzerClientOptions {
        rust_analyzer_path: opts.rust_analyzer_path.clone(),
        workspace_root: root.clone(),
        timeout_ms: opts.timeout_ms,
    })
    .map_err(|e| format!("rust-analyzer error: {e}"))?;
    client
        .start()
        .await
        .map_err(|e| format!("rust-analyzer error: start: {e}"))?;
    let health = client
        .server_status()
        .and_then(|s| s.get("health"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    if health != "ok" {
        let message = client
            .server_status()
            .and_then(|s| s.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("no message")
            .to_string();
        let _ = client.stop().await;
        return Err(format!(
            "rust-analyzer error: the workspace loaded with health `{health}`, so uses inside macros can be missed: {message}"
        ));
    }
    let result = walk(&mut client, &layout, &root, &work, &files, opts, sel).await;
    let _ = client.stop().await;
    result
}

async fn walk(
    client: &mut RustAnalyzerClient,
    layout: &Layout,
    root: &Path,
    work: &Path,
    files: &[(String, String, String)],
    opts: &SelectOptions,
    sel: &mut SymbolSelection,
) -> Result<(), String> {
    // Where each walk started, and who uses what, so the trace can say what each starting point reached.
    let mut starts: Vec<(Node, String)> = Vec::new();
    let mut edges: HashMap<Node, Vec<Node>> = HashMap::new();
    let mut test_at: HashMap<Node, String> = HashMap::new();
    let mut w = Walker {
        client,
        files: HashMap::new(),
        include_trait_impls: opts.include_trait_impls,
    };

    // The changed items: symbols of the old text (opened over the file), then
    // of the new text (the file on disk).
    let mut queue: VecDeque<Node> = VecDeque::new();
    for (rel, old, new) in files {
        let abs = root.join(rel);
        // Old text over the file, then the new text, then back to the disk,
        // which holds the new text. Notifications are handled in order, so
        // each answer is for the text just sent.
        let lsp = |e: SharpError| format!("rust-analyzer error: {e}");
        w.client.open_file(&abs, old).await.map_err(lsp)?;
        let old_syms = w.symbols(&abs).await;
        w.client.change_file(&abs, new).await.map_err(lsp)?;
        let new_syms = w.symbols(&abs).await;
        w.client.close_file(&abs).await.map_err(lsp)?;
        let (old_syms, new_syms) = (old_syms?, new_syms?);
        let found = classify(rel, old, &old_syms, new, &new_syms)?;
        sel.doctests |= found.doctests;
        sel.changed_items.extend(found.items);
        let new_items = flatten(&new_syms);
        for key in found.seeds {
            if let Some(it) = new_items.iter().find(|i| i.key == key) {
                let node = Node {
                    file: abs.clone(),
                    pos: it.selection.start,
                };
                starts.push((node.clone(), format!("{rel}::{key}")));
                queue.push_back(node);
            }
        }
    }
    // The entry points a boundary map names. One that is not an item of the head is a refusal, never a shorter
    // walk.
    for entry in opts.forge.iter().flat_map(|f| &f.entry_points) {
        let abs = work.join(&entry.file);
        if !abs.is_file() {
            return Err(format!(
                "{}: the entry point's file {} is not in the commit",
                entry.label, entry.file
            ));
        }
        let idx = w.index(&abs).await?;
        let Some(it) = idx.items.iter().find(|i| i.key == entry.item) else {
            return Err(format!(
                "{}: `{}` is not an item of {}",
                entry.label, entry.item, entry.file
            ));
        };
        let node = Node {
            file: abs.clone(),
            pos: it.selection.start,
        };
        starts.push((node.clone(), entry.label.clone()));
        queue.push_back(node);
    }
    let deadline = opts.forge.as_ref().and_then(|f| f.deadline);

    // The walk: from each item to the items that use it, to the tests.
    let follow_impls = w.include_trait_impls;
    let mut aliases: HashSet<(PathBuf, Pos)> = HashSet::new();
    let mut seen: HashSet<Node> = HashSet::new();
    let mut tests: BTreeMap<String, SelectedTest> = BTreeMap::new();
    while let Some(node) = queue.pop_front() {
        if !seen.insert(node.clone()) {
            continue;
        }
        if deadline.is_some_and(|d| Instant::now() > d) {
            return Err("the selection ran past its time limit, so everything runs".to_string());
        }
        if seen.len() > opts.max_nodes {
            return Err(format!(
                "the reach passed {} items, so the package set stands",
                opts.max_nodes
            ));
        }
        let idx = w.index(&node.file).await?;
        let Some(item) = idx
            .items
            .iter()
            .find(|i| i.selection.start == node.pos)
            .cloned()
        else {
            return Err(format!(
                "rust-analyzer error: no item at {}:{}",
                node.file.display(),
                node.pos.line + 1
            ));
        };
        let text = slice(&idx.text, item.range).to_string();
        if is_fn(item.kind) && is_test(&text) {
            let t = test_of(layout, &node.file, &item)?;
            test_at.insert(node.clone(), t.id.clone());
            tests.insert(t.id.clone(), t);
            continue;
        }
        if is_pub(&split_item(&text, item.kind).header) {
            sel.doctests = true;
        }
        let mut next: Vec<(PathBuf, Span, bool)> = Vec::new();
        for (f, r) in w.locations("textDocument/references", &node).await? {
            next.push((f, r, false));
        }
        // Trait-impl edges are always asked for, so a dropped edge still
        // counts as a use below; the walk skips them when they are off.
        if item.parent_kind == Some(K_OBJECT) && in_trait_context(&item) {
            for (f, r) in w.locations("textDocument/declaration", &node).await? {
                next.push((f, r, true));
            }
        }
        if item.parent_kind == Some(K_INTERFACE) {
            for (f, r) in w.locations("textDocument/implementation", &node).await? {
                next.push((f, r, true));
            }
        }
        // rust-analyzer found no use at all, not even one a dropped
        // trait-impl edge would follow: the item is reached some other way
        // (a macro, a path in a string such as `#[serde(default = "f")]`, a
        // test harness's `main`, FFI), or by nothing. Either way it cannot be
        // placed.
        if next.is_empty() {
            return Err(format!(
                "no use of `{}` found in {}: it may be reached by a macro, a path in a string or FFI",
                item.name,
                node.file.strip_prefix(root).unwrap_or(&node.file).display()
            ));
        }
        let mut next: VecDeque<(PathBuf, Span, bool)> = next.into();
        while let Some((f, r, trait_edge)) = next.pop_front() {
            if !f.starts_with(root) {
                continue;
            }
            let idx = w.index(&f).await?;
            // A `use` sits at the top of a file or of a module, trait or impl
            // block, never inside a function's own symbol.
            let holder = innermost(&idx.items, r.start);
            let in_use = holder.is_none_or(|h| h.container) && in_use_item(&idx.text, r.start);
            match holder {
                Some(holder) if !in_use => {
                    // A reference that is an item's own name is an
                    // implementation of a trait item: a trait-impl edge.
                    let is_impl_site = holder.selection.start == r.start;
                    if (is_impl_site || trait_edge) && !follow_impls {
                        continue;
                    }
                    let user = Node {
                        file: f.clone(),
                        pos: holder.selection.start,
                    };
                    edges.entry(node.clone()).or_default().push(user.clone());
                    queue.push_back(user);
                }
                _ if in_use => {
                    // A plain import or re-export: uses through it name the
                    // item itself, and `references` lists them. A renamed one
                    // (`pub use a::f as g`) is not followed by rust-analyzer,
                    // so every word `g` in the workspace is checked with
                    // `textDocument/definition`.
                    let Some(alias) = alias_after(&idx.text, r.end) else {
                        continue;
                    };
                    if !aliases.insert((f.clone(), r.start)) {
                        continue;
                    }
                    for (file, pos) in word_sites(root, &alias) {
                        let at = Node {
                            file: file.clone(),
                            pos,
                        };
                        let defs = w.locations("textDocument/definition", &at).await?;
                        if defs
                            .iter()
                            .any(|(df, dr)| *df == node.file && dr.start == node.pos)
                        {
                            let span = Span {
                                start: pos,
                                end: pos,
                            };
                            next.push_back((file, span, false));
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "a reference outside any item at {}:{}",
                        f.strip_prefix(root).unwrap_or(&f).display(),
                        r.start.line + 1
                    ))
                }
            }
        }
    }
    sel.items_visited = seen.len();
    if opts.forge.is_some() {
        for (start, label) in &starts {
            let mut reached: BTreeSet<String> = BTreeSet::new();
            let mut visited: HashSet<&Node> = HashSet::new();
            let mut stack = vec![start];
            while let Some(at) = stack.pop() {
                if !visited.insert(at) {
                    continue;
                }
                if let Some(id) = test_at.get(at) {
                    reached.insert(id.clone());
                }
                stack.extend(edges.get(at).into_iter().flatten());
            }
            sel.reach.push(Reach {
                from: label.clone(),
                tests: reached.into_iter().collect(),
            });
        }
    }
    let mut by_target: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
    for t in tests.values() {
        by_target
            .entry((t.package.clone(), t.target_kind.clone(), t.target.clone()))
            .or_default()
            .push(t.path.clone());
    }
    sel.cargo_test_args = by_target
        .into_iter()
        .map(|((pkg, kind, target), paths)| {
            let mut a = vec!["-p".to_string(), pkg];
            match kind.as_str() {
                "lib" => a.push("--lib".into()),
                k => {
                    a.push(format!("--{k}"));
                    a.push(target);
                }
            }
            a.push("--".into());
            a.push("--exact".into());
            a.extend(paths);
            a
        })
        .collect();
    sel.selected_packages = tests
        .values()
        .map(|t| t.package.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    sel.selected_tests = tests.keys().cloned().collect();
    sel.tests = tests.into_values().collect();
    Ok(())
}

/// Name a test the way `cargo test` prints it.
fn test_of(layout: &Layout, file: &Path, item: &FlatItem) -> Result<SelectedTest, String> {
    let unplaced = || format!("test `{}` in {} is in no target", item.name, file.display());
    let pkg = layout.package_of(file).ok_or_else(unplaced)?;
    let (target, mut path) = layout.target_of(pkg, file).ok_or_else(unplaced)?;
    path.extend(item.modules.iter().cloned());
    path.push(item.name.clone());
    let kind = if target.kinds.iter().any(|k| k == "lib" || k == "proc-macro") {
        "lib"
    } else if target.kinds.iter().any(|k| k == "bin") {
        "bin"
    } else {
        "test"
    };
    let src = target
        .src
        .strip_prefix(&pkg.dir)
        .unwrap_or(&target.src)
        .to_string_lossy()
        .into_owned();
    let path = path.join("::");
    Ok(SelectedTest {
        id: format!("{}/{}::{}", pkg.name, src, path),
        package: pkg.name.clone(),
        target_kind: kind.into(),
        target: target.name.clone(),
        target_src: src,
        path,
    })
}

// ── The verb ─────────────────────────────────────────────────────────────────

pub fn command() -> Command {
    Command::new("symbol-selection")
        .about(
            "The tests that reach the items a change touched, by rust-analyzer (shadow mode; \
             ci/select-packages.sh records it beside the package selection)",
        )
        .arg(
            Arg::new("base")
                .long("base")
                .required(true)
                .value_name("REV")
                .help("The revision the change is measured from (the merge base)"),
        )
        .arg(
            Arg::new("head")
                .long("head")
                .default_value("HEAD")
                .value_name("REV")
                .help("The revision under test; the working tree must match it"),
        )
        .arg(
            Arg::new("metadata")
                .long("metadata")
                .required(true)
                .value_name("FILE")
                .help("`cargo metadata --format-version 1` output for the workspace"),
        )
        .arg(
            Arg::new("drop-trait-impls")
                .long("drop-trait-impls")
                .action(clap::ArgAction::SetTrue)
                .help("Do not follow trait-impl edges (the defeat run)"),
        )
        .arg(
            Arg::new("max-nodes")
                .long("max-nodes")
                .default_value("5000")
                .value_parser(clap::value_parser!(usize))
                .help("Fall back when the walk visits more items than this"),
        )
        .arg(
            Arg::new("timeout-ms")
                .long("timeout-ms")
                .default_value("120000")
                .value_parser(clap::value_parser!(u64))
                .help("Timeout for each rust-analyzer request"),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let meta_path = matches
        .get_one::<String>("metadata")
        .expect("required argument");
    let metadata: Value = serde_json::from_str(
        &std::fs::read_to_string(meta_path)
            .map_err(|e| SharpError::Usage(format!("cannot read {meta_path}: {e}")))?,
    )
    .map_err(|e| SharpError::Usage(format!("{meta_path} is not JSON: {e}")))?;
    let opts = SelectOptions {
        base: matches
            .get_one::<String>("base")
            .cloned()
            .unwrap_or_default(),
        head: matches
            .get_one::<String>("head")
            .cloned()
            .unwrap_or_default(),
        metadata,
        include_trait_impls: !matches.get_flag("drop-trait-impls"),
        max_nodes: *matches.get_one::<usize>("max-nodes").expect("default"),
        rust_analyzer_path: None,
        timeout_ms: *matches.get_one::<u64>("timeout-ms").expect("default"),
        forge: None,
    };
    serde_json::to_value(select(repo, &opts)).map_err(|e| SharpError::Protocol(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(name: &str, kind: u32, l0: u32, l1: u32, children: Vec<Symbol>) -> Symbol {
        let span = Span {
            start: Pos {
                line: l0,
                character: 0,
            },
            end: Pos {
                line: l1,
                character: 10_000,
            },
        };
        Symbol {
            name: name.into(),
            kind,
            range: span,
            selection: span,
            children,
        }
    }

    #[test]
    fn offset_counts_utf16_columns() {
        let t = "ab\né x\n";
        assert_eq!(
            offset(
                t,
                Pos {
                    line: 1,
                    character: 1
                }
            ),
            5
        );
        assert_eq!(
            offset(
                t,
                Pos {
                    line: 9,
                    character: 0
                }
            ),
            t.len()
        );
    }

    #[test]
    fn split_separates_docs_attributes_header_and_body() {
        let p = split_item(
            "/// Doc.\n#[cfg(any(\n    test,\n))]\n#[test]\npub fn f(x: u32) -> u32 {\n    x\n}",
            K_FUNCTION,
        );
        assert_eq!(p.docs, vec!["/// Doc."]);
        assert_eq!(p.attrs.len(), 4, "{:?}", p.attrs);
        assert_eq!(p.header, "pubfnf(x:u32)->u32");
        assert!(p.body.contains('x'));
        assert!(is_pub(&p.header));
        assert!(!is_pub("pub(crate)fnf()"));
        assert!(is_test("#[test]\nfn t() {}"));
        assert!(is_test("#[tokio::test]\nasync fn t() {}"));
        assert!(!is_test("fn t() {}"));
    }

    #[test]
    fn residue_ignores_item_bodies_and_comments_only() {
        let a = "use x;\n// note\nfn f() {}\n";
        let b = "use x;\n\nfn f() { 1 }\n";
        let holes = [sym("f", K_FUNCTION, 2, 2, vec![]).range];
        assert_eq!(residue(a, None, &holes), residue(b, None, &holes));
        let c = "use y;\n\nfn f() {}\n";
        assert_ne!(residue(a, None, &holes), residue(c, None, &holes));
    }

    #[test]
    fn a_private_body_change_is_placed_and_a_pub_signature_change_falls_back() {
        let syms = vec![
            sym("helper", K_FUNCTION, 0, 2, vec![]),
            sym("api", K_FUNCTION, 3, 5, vec![]),
        ];
        let old = "fn helper() -> u32 {\n    1\n}\npub fn api() -> u32 {\n    helper()\n}\n";
        let body = "fn helper() -> u32 {\n    2\n}\npub fn api() -> u32 {\n    helper()\n}\n";
        let got = classify("src/lib.rs", old, &syms, body, &syms).expect("placed");
        assert_eq!(got.seeds, vec!["helper"]);
        assert_eq!(got.items[0].change, "body");
        assert!(
            !got.doctests,
            "a private body change reaches no doctest by itself"
        );

        let sig = "fn helper() -> u32 {\n    1\n}\npub fn api() -> u64 {\n    helper()\n}\n";
        let why = classify("src/lib.rs", old, &syms, sig, &syms).unwrap_err();
        assert!(why.starts_with("public API change"), "{why}");
    }

    #[test]
    fn macro_cfg_include_and_outside_changes_fall_back() {
        let one = |old: &str, new: &str| {
            let syms = vec![sym("m", K_FUNCTION, 0, 2, vec![])];
            classify("src/lib.rs", old, &syms, new, &syms).unwrap_err()
        };
        let why = one(
            "macro_rules! m {\n () => { 1 };\n}\n",
            "macro_rules! m {\n () => { 2 };\n}\n",
        );
        assert!(why.starts_with("macro change"), "{why}");
        let why = one(
            "#[cfg(unix)]\nfn m() {\n}\n",
            "#[cfg(windows)]\nfn m() {\n}\n",
        );
        assert!(why.starts_with("cfg change"), "{why}");
        let why = one(
            "fn m() {\n include_str!(\"a\");\n}\n",
            "fn m() {\n include_str!(\"b\");\n}\n",
        );
        assert!(why.starts_with("include_str!"), "{why}");
        let why = one("fn m() {\n 1;\n}\nuse a;\n", "fn m() {\n 1;\n}\nuse b;\n");
        assert!(why.starts_with("change outside any item"), "{why}");
    }

    #[test]
    fn trait_and_generic_signatures_fall_back() {
        let tr = |l0, l1, ch| sym("T", K_INTERFACE, l0, l1, ch);
        let syms = vec![tr(0, 2, vec![sym("go", K_METHOD, 1, 1, vec![])])];
        let why = classify(
            "src/lib.rs",
            "trait T {\nfn go(&self);\n}\n",
            &syms,
            "trait T {\nfn go(&self, x: u8);\n}\n",
            &syms,
        )
        .unwrap_err();
        assert!(why.starts_with("trait signature change"), "{why}");
        let g = vec![sym("f", K_FUNCTION, 0, 0, vec![])];
        let why = classify(
            "src/lib.rs",
            "fn f<T: Copy>(t: T) {}\n",
            &g,
            "fn f<T: Clone>(t: T) {}\n",
            &g,
        )
        .unwrap_err();
        assert!(why.starts_with("generic signature change"), "{why}");
    }

    #[test]
    fn in_use_item_sees_imports_and_reexports() {
        let t = "pub use a::{\n    b,\n    c,\n};\nfn f() {}\n";
        assert!(in_use_item(
            t,
            Pos {
                line: 2,
                character: 4
            }
        ));
        assert!(!in_use_item(
            t,
            Pos {
                line: 4,
                character: 3
            }
        ));
    }
}
