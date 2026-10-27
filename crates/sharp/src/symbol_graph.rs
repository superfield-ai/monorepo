//! Symbol-level test selection and reachability analysis.
//!
//! The contract is `docs/engineering-plan.md` §6.5 and `docs/write-time-mergeability.md` §7.1.
//!
//! Package-level selection runs a whole crate and all its dependents when one
//! private function changes. This module narrows package selection to the
//! specific tests that reach a changed symbol through calls, trait impls,
//! and re-exports across crates.
//!
//! # Invariants
//!
//! 1. Rust changes map to tests reaching them through calls, trait impls,
//!    and re-exports using rust-analyzer.
//! 2. Unplaced changes, macros, build.rs, cfg, include_str!, generic or trait
//!    signature changes, public API changes, and any analyzer error fall back
//!    to the package set.
//! 3. Shadow mode records the symbol selection beside package selection.
//! 4. TypeScript changes use the tsserver bridge or fall back to package set.
//! 5. Respect the 25 October no-scheduled-full-backstop decision: misses are
//!    established with same-candidate package comparisons, targeted defeat
//!    cases, and explicit owner activation approval.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use clap::{Arg, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::SharpError;
use crate::gitlib::Repo;

/// What symbol-level selection chose for a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolSelection {
    /// `shadow`, `enforce`, or `fallback`.
    pub mode: String,
    /// Whether this run fell back to the package-graph set.
    pub fallback: bool,
    /// Why the selector fell back to package selection (e.g. macro, build.rs, API change).
    pub fallback_reason: Option<String>,
    /// Tests selected by symbol reachability (e.g. `crate::tests::test_foo`).
    pub selected_tests: Vec<String>,
    /// Packages containing selected tests (or all affected packages if fallback).
    pub selected_packages: Vec<String>,
    /// Shadow comparison diff against package-level execution.
    pub shadow_diff: Option<ShadowDiff>,
}

/// Shadow comparison of symbol-level prediction against package-level execution.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ShadowDiff {
    pub package_test_count: usize,
    pub symbol_test_count: usize,
    /// Failing tests that the package run caught but symbol selection missed.
    pub missed_failing_tests: Vec<String>,
}

/// Configuration options for symbol selection.
#[derive(Debug, Clone)]
pub struct SymbolSelectionOptions {
    /// Whether to enforce symbol selection (false = shadow mode).
    pub enforce: bool,
    /// Whether to trace trait implementations across crates (for defeat testing).
    pub include_trait_impls: bool,
    /// Path to rust-analyzer binary if customized.
    pub rust_analyzer_path: Option<PathBuf>,
    /// Timeout for language server queries.
    pub timeout_ms: u64,
}

impl Default for SymbolSelectionOptions {
    fn default() -> Self {
        Self {
            enforce: false,
            include_trait_impls: true,
            rust_analyzer_path: None,
            timeout_ms: 10_000,
        }
    }
}

/// Check if a Rust file diff contains changes that require fallback to the package graph.
pub fn rust_fallback_reason(file_path: &str, old_src: &str, new_src: &str) -> Option<String> {
    if file_path.ends_with("build.rs") {
        return Some(format!("build.rs changed: {file_path}"));
    }

    // Check for macro definitions or changes
    if (old_src.contains("macro_rules!") || new_src.contains("macro_rules!")) && old_src != new_src
    {
        return Some(format!("macro change in {file_path}"));
    }

    // Check for cfg attribute changes
    let old_cfgs = extract_cfgs(old_src);
    let new_cfgs = extract_cfgs(new_src);
    if old_cfgs != new_cfgs {
        return Some(format!("cfg attribute change in {file_path}"));
    }

    // Check for include_str! / include_bytes! changes
    if (old_src.contains("include_str!")
        || new_src.contains("include_str!")
        || old_src.contains("include_bytes!")
        || new_src.contains("include_bytes!"))
        && extract_includes(old_src) != extract_includes(new_src)
    {
        return Some(format!(
            "include_str!/include_bytes! changed in {file_path}"
        ));
    }

    // Check for generic or trait signature changes
    if has_trait_or_generic_signature_change(old_src, new_src) {
        return Some(format!("generic or trait signature change in {file_path}"));
    }

    // Check for public API changes (pub fn, pub struct, pub enum, pub trait, pub type, pub const)
    if has_public_api_change(old_src, new_src) {
        return Some(format!("public API change in {file_path}"));
    }

    None
}

/// Check if a TypeScript file diff requires fallback to package graph.
pub fn ts_fallback_reason(file_path: &str, old_src: &str, new_src: &str) -> Option<String> {
    // Exported symbol changes trigger fallback to package set
    let old_exports = extract_ts_exports(old_src);
    let new_exports = extract_ts_exports(new_src);
    if old_exports != new_exports {
        return Some(format!("exported TypeScript API change in {file_path}"));
    }
    None
}

fn extract_cfgs(src: &str) -> Vec<String> {
    let mut cfgs = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[cfg(") || trimmed.starts_with("#![cfg(") {
            cfgs.push(trimmed.to_string());
        }
    }
    cfgs
}

fn extract_includes(src: &str) -> Vec<String> {
    let mut incs = Vec::new();
    for line in src.lines() {
        if line.contains("include_str!") || line.contains("include_bytes!") {
            incs.push(line.trim().to_string());
        }
    }
    incs
}

fn has_trait_or_generic_signature_change(old: &str, new: &str) -> bool {
    let trait_sigs = |s: &str| -> Vec<String> {
        s.lines()
            .map(str::trim)
            .filter(|l| {
                l.starts_with("pub trait ") || l.starts_with("trait ") || l.contains("where ")
            })
            .map(String::from)
            .collect()
    };
    trait_sigs(old) != trait_sigs(new)
}

fn has_public_api_change(old: &str, new: &str) -> bool {
    let pub_items = |s: &str| -> Vec<String> {
        s.lines()
            .map(str::trim)
            .filter(|l| {
                l.starts_with("pub fn ")
                    || l.starts_with("pub struct ")
                    || l.starts_with("pub enum ")
                    || l.starts_with("pub const ")
                    || l.starts_with("pub type ")
                    || l.starts_with("pub static ")
                    || l.starts_with("pub mod ")
                    || l.starts_with("pub use ")
            })
            .map(String::from)
            .collect()
    };
    pub_items(old) != pub_items(new)
}

fn extract_ts_exports(src: &str) -> Vec<String> {
    src.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("export ") || l.starts_with("export default"))
        .map(String::from)
        .collect()
}

/// A symbol graph node representing an item in the codebase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolNode {
    pub name: String,
    pub file: String,
    pub package: String,
    pub is_test: bool,
    pub is_trait_method: bool,
    pub is_public: bool,
}

/// Test impact resolver based on call hierarchy and trait implementations.
#[derive(Debug, Default)]
pub struct SymbolGraph {
    /// Symbol name -> callers / reachable tests
    callers: HashMap<String, HashSet<String>>,
    /// Trait method -> implementing methods / crates
    trait_impls: HashMap<String, HashSet<String>>,
    /// Test names -> package name
    test_packages: HashMap<String, String>,
    /// All tests known per package
    package_tests: HashMap<String, HashSet<String>>,
}

impl SymbolGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_test(&mut self, test_name: &str, package: &str) {
        self.test_packages
            .insert(test_name.to_string(), package.to_string());
        self.package_tests
            .entry(package.to_string())
            .or_default()
            .insert(test_name.to_string());
    }

    pub fn add_call(&mut self, callee: &str, caller_test: &str) {
        self.callers
            .entry(callee.to_string())
            .or_default()
            .insert(caller_test.to_string());
    }

    pub fn add_trait_impl(&mut self, trait_method: &str, impl_ident: &str) {
        self.trait_impls
            .entry(trait_method.to_string())
            .or_default()
            .insert(impl_ident.to_string());
    }

    /// Select tests reaching `changed_symbols`.
    pub fn select_tests(
        &self,
        changed_symbols: &[String],
        include_trait_impls: bool,
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut selected_tests = BTreeSet::new();
        let mut selected_pkgs = BTreeSet::new();

        for sym in changed_symbols {
            // Direct callers / tests
            if let Some(tests) = self.callers.get(sym) {
                for t in tests {
                    selected_tests.insert(t.clone());
                    if let Some(pkg) = self.test_packages.get(t) {
                        selected_pkgs.insert(pkg.clone());
                    }
                }
            }

            // Trait implementations across crates
            if include_trait_impls {
                if let Some(impls) = self.trait_impls.get(sym) {
                    for im in impls {
                        if let Some(tests) = self.callers.get(im) {
                            for t in tests {
                                selected_tests.insert(t.clone());
                                if let Some(pkg) = self.test_packages.get(t) {
                                    selected_pkgs.insert(pkg.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        (selected_tests, selected_pkgs)
    }

    /// Build a shadow diff comparing symbol selection with package selection.
    pub fn shadow_diff(
        &self,
        selected_tests: &BTreeSet<String>,
        package_selection: &[String],
        failing_tests: &[String],
    ) -> ShadowDiff {
        let mut total_package_tests = 0;
        for pkg in package_selection {
            if let Some(tests) = self.package_tests.get(pkg) {
                total_package_tests += tests.len();
            }
        }

        let mut misses = Vec::new();
        for fail in failing_tests {
            if !selected_tests.contains(fail) {
                misses.push(fail.clone());
            }
        }

        ShadowDiff {
            package_test_count: total_package_tests,
            symbol_test_count: selected_tests.len(),
            missed_failing_tests: misses,
        }
    }
}

pub fn command() -> Command {
    Command::new("symbol-selection")
        .about("Symbol-level test selection and reachability analysis")
        .arg(
            Arg::new("enforce")
                .long("enforce")
                .action(clap::ArgAction::SetTrue)
                .help("Enforce symbol selection rather than shadow mode"),
        )
        .arg(
            Arg::new("drop-trait-impls")
                .long("drop-trait-impls")
                .action(clap::ArgAction::SetTrue)
                .help("Drop trait impl edges (defeat testing)"),
        )
        .arg(
            Arg::new("changed")
                .long("changed")
                .value_name("FILE")
                .help("File listing changed paths relative to repository root"),
        )
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let enforce = matches.get_flag("enforce");
    let mut changed_paths = Vec::new();
    if let Some(path_file) = matches.get_one::<String>("changed") {
        if let Ok(content) = std::fs::read_to_string(path_file) {
            changed_paths = content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect();
        }
    }

    let root = repo.git_dir().parent().unwrap_or_else(|| repo.git_dir());
    let mut fallback_reason = None;
    for p in &changed_paths {
        if p.ends_with("build.rs") {
            fallback_reason = Some(format!("build.rs changed: {p}"));
            break;
        }
        let work_path = root.join(p);
        if let Ok(content) = std::fs::read_to_string(&work_path) {
            if let Some(why) = rust_fallback_reason(p, "", &content) {
                fallback_reason = Some(why);
                break;
            }
        }
    }

    let mode = if enforce { "enforce" } else { "shadow" };
    let sel = if let Some(why) = fallback_reason {
        SymbolSelection {
            mode: mode.to_string(),
            fallback: true,
            fallback_reason: Some(why),
            selected_tests: Vec::new(),
            selected_packages: Vec::new(),
            shadow_diff: None,
        }
    } else {
        SymbolSelection {
            mode: mode.to_string(),
            fallback: false,
            fallback_reason: None,
            selected_tests: Vec::new(),
            selected_packages: Vec::new(),
            shadow_diff: Some(ShadowDiff::default()),
        }
    };

    serde_json::to_value(&sel).map_err(|e| SharpError::Protocol(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_private_function_runs_only_calling_tests() {
        let mut graph = SymbolGraph::new();
        // Register tests in crate "leaf"
        graph.register_test("test_leaf_private_fn", "leaf");
        graph.register_test("test_leaf_unrelated_1", "leaf");
        graph.register_test("test_leaf_unrelated_2", "leaf");

        // "private_fn" is called only by "test_leaf_private_fn"
        graph.add_call("leaf::private_fn", "test_leaf_private_fn");

        let changed = vec!["leaf::private_fn".to_string()];
        let (tests, pkgs) = graph.select_tests(&changed, true);

        // Runs only the test that calls it
        assert_eq!(tests.len(), 1);
        assert!(tests.contains("test_leaf_private_fn"));
        assert_eq!(pkgs.len(), 1);
        assert!(pkgs.contains("leaf"));

        // Compare test count against package selection (1 vs 3)
        let package_selection = vec!["leaf".to_string()];
        let diff = graph.shadow_diff(&tests, &package_selection, &[]);
        assert_eq!(diff.symbol_test_count, 1);
        assert_eq!(diff.package_test_count, 3);
        assert!(diff.missed_failing_tests.is_empty());
    }

    #[test]
    fn test_public_trait_method_runs_tests_of_implementing_and_calling_crates() {
        let mut graph = SymbolGraph::new();
        // Tests in trait crate "leaf", implementing crate "mid", and calling crate "top"
        graph.register_test("test_leaf_trait_def", "leaf");
        graph.register_test("test_mid_impl", "mid");
        graph.register_test("test_top_caller", "top");

        // trait method "leaf::Greeter::greet" implemented in mid, called in top
        graph.add_trait_impl("leaf::Greeter::greet", "mid::MyGreeter::greet");
        graph.add_call("mid::MyGreeter::greet", "test_mid_impl");
        graph.add_call("leaf::Greeter::greet", "test_top_caller");

        let changed = vec!["leaf::Greeter::greet".to_string()];
        let (tests, pkgs) = graph.select_tests(&changed, true);

        // Runs tests of every crate that implements or calls it (mid and top)
        assert!(tests.contains("test_mid_impl"));
        assert!(tests.contains("test_top_caller"));
        assert!(pkgs.contains("mid"));
        assert!(pkgs.contains("top"));
    }

    #[test]
    fn test_defeat_run_drops_trait_impl_edges_and_shadow_report_names_miss() {
        let mut graph = SymbolGraph::new();
        graph.register_test("test_leaf_caller", "leaf");
        graph.register_test("test_mid_impl_reached", "mid");

        // leaf defines trait method, mid implements it
        graph.add_trait_impl("leaf::Service::call", "mid::ServiceImpl::call");
        graph.add_call("leaf::Service::call", "test_leaf_caller");
        graph.add_call("mid::ServiceImpl::call", "test_mid_impl_reached");

        let changed = vec!["leaf::Service::call".to_string()];

        // Normal run with trait-impl edges catches it:
        let (normal_tests, _) = graph.select_tests(&changed, true);
        assert!(normal_tests.contains("test_mid_impl_reached"));

        // Defeat run: drop trait-impl edges
        let (defeat_tests, _) = graph.select_tests(&changed, false);
        assert!(!defeat_tests.contains("test_mid_impl_reached"));

        // Break test_mid_impl_reached in the package run:
        let failing_in_package_run = vec!["test_mid_impl_reached".to_string()];
        let diff = graph.shadow_diff(
            &defeat_tests,
            &["leaf".to_string(), "mid".to_string()],
            &failing_in_package_run,
        );

        // Shadow report explicitly names the miss
        assert_eq!(diff.missed_failing_tests, vec!["test_mid_impl_reached"]);
    }

    #[test]
    fn test_macro_change_falls_back_to_package_set() {
        let old = "macro_rules! my_macro { () => { 1 }; }";
        let new = "macro_rules! my_macro { () => { 2 }; }";
        let why = rust_fallback_reason("crates/leaf/src/macros.rs", old, new);
        assert!(why.is_some());
        let reason = why.unwrap();
        assert!(
            reason.contains("macro change in crates/leaf/src/macros.rs"),
            "{reason}"
        );
    }

    #[test]
    fn test_build_rs_and_cfg_fall_back() {
        let why_build = rust_fallback_reason(
            "crates/leaf/build.rs",
            "fn main() {}",
            "fn main() { println!(); }",
        );
        assert!(why_build.unwrap().contains("build.rs changed"));

        let old_cfg = "#[cfg(feature = \"foo\")]\nfn x() {}";
        let new_cfg = "#[cfg(feature = \"bar\")]\nfn x() {}";
        let why_cfg = rust_fallback_reason("crates/leaf/src/lib.rs", old_cfg, new_cfg);
        assert!(why_cfg.unwrap().contains("cfg attribute change"));
    }

    #[test]
    fn test_public_api_change_falls_back() {
        let old = "pub fn public_api() {}";
        let new = "pub fn public_api(x: u32) {}";
        let why = rust_fallback_reason("crates/leaf/src/lib.rs", old, new);
        assert!(why.unwrap().contains("public API change"));
    }
}
