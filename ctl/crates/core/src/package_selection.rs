//! The package selection a scoped merge run records, and the gate's check of
//! it (`ci-selection-verified-and-shown-by-forgectl`).
//!
//! `ci/write-test-report.py` writes the selection under the `selection` key of
//! the CI test report: the mode (`scoped` or `all`), and for every package
//! whether it was selected or skipped, with the reason. forgectl carries it
//! onto the recorded result so `show-feature` and `check-merge-ready` can print
//! it, and so the merge gate can compare it with what trunk's selector chooses
//! for the same diff (`forge_workflow::scope`). A report with no `selection`
//! key is a run recorded before the selector existed. It is read as a full
//! run and accepted.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The mode string of a run that tested every package.
pub const MODE_ALL: &str = "all";

/// What a run recorded about which packages it tested.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackageSelection {
    /// `scoped` or `all`.
    #[serde(default)]
    pub mode: String,
    /// Why the run was `all`; empty for a scoped run.
    #[serde(default)]
    pub reason: String,
    /// Package name to the reason it was selected.
    #[serde(default)]
    pub selected: BTreeMap<String, String>,
    /// Package name to the reason it was skipped.
    #[serde(default)]
    pub skipped: BTreeMap<String, String>,
    /// Level three's symbol selection, recorded beside the package selection.
    /// Shadow mode: it is shown, never used to refuse or accept a run.
    #[serde(default)]
    pub symbol_selection: Option<SymbolSelectionRecord>,
}

/// Symbol-level test selection record (feature `ci-merge-runs-select-by-symbol-graph`,
/// monorepo `docs/engineering-strategy.md`, "Symbol-level merge runs").
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SymbolSelectionRecord {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub fallback: bool,
    #[serde(default)]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub selected_tests: Vec<String>,
    #[serde(default)]
    pub selected_packages: Vec<String>,
    #[serde(default)]
    pub shadow_diff: Option<ShadowDiffRecord>,
}

/// Shadow comparison of symbol-level prediction against package-level run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ShadowDiffRecord {
    #[serde(default)]
    pub package_test_count: usize,
    #[serde(default)]
    pub symbol_test_count: usize,
    #[serde(default)]
    pub misses: Vec<String>,
}

impl PackageSelection {
    pub fn is_all(&self) -> bool {
        self.mode == MODE_ALL
    }

    /// The lines `show-feature` and `check-merge-ready` print, without
    /// indentation. A run with no record reads as a full run.
    pub fn lines(record: Option<&PackageSelection>) -> Vec<String> {
        let Some(s) = record else {
            return vec![
                "package selection: none recorded (every package assumed, accepted)".to_string(),
            ];
        };
        let mut out = vec![format!(
            "package selection: {} ({} selected, {} skipped){}",
            if s.mode.is_empty() {
                "unknown"
            } else {
                &s.mode
            },
            s.selected.len(),
            s.skipped.len(),
            if s.reason.is_empty() {
                String::new()
            } else {
                format!(": {}", s.reason)
            }
        )];
        for (name, why) in &s.selected {
            out.push(format!("selected {name}: {why}"));
        }
        for (name, why) in &s.skipped {
            out.push(format!("skipped {name}: {why}"));
        }
        if let Some(sym) = &s.symbol_selection {
            let status = if sym.fallback {
                format!(
                    "fallback ({})",
                    sym.fallback_reason.as_deref().unwrap_or("unknown")
                )
            } else {
                format!(
                    "{} tests across {} packages",
                    sym.selected_tests.len(),
                    sym.selected_packages.len()
                )
            };
            out.push(format!("symbol selection: {} ({})", sym.mode, status));
            if let Some(diff) = &sym.shadow_diff {
                if !diff.misses.is_empty() {
                    out.push(format!("shadow report miss: {}", diff.misses.join(", ")));
                }
            }
        }
        out
    }
}

/// What trunk's selector chose for the branch's diff, as the gate recomputed
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExpectedPackages {
    /// Every package the lane can test (`list_ci_packages` on trunk).
    pub universe: Vec<String>,
    /// The selector could not place the change (or a rule says the change
    /// touches the gate), so every package in `universe` is required.
    pub all: bool,
    /// The packages the selector chose when it did not answer `all`.
    pub selected: Vec<String>,
}

/// The gate's half of the package-scoped merge run: the recorded selected set
/// must contain every package trunk's selector chose. A recorded `all` run
/// must contain the whole universe. Extra packages are fine, since testing
/// more proves more. `Err` names the omitted packages.
pub fn verify_package_selection(
    expected: &ExpectedPackages,
    recorded: &PackageSelection,
) -> Result<(), String> {
    let required: Vec<&String> = if expected.all || recorded.is_all() {
        // A recorded full run promises the whole universe. Names the selector
        // adds outside it (cdp-runner, superfield) are not in a full run's
        // package list, so only the universe is required of it.
        let mut r: Vec<&String> = expected.universe.iter().collect();
        if !recorded.is_all() {
            r.extend(
                expected
                    .selected
                    .iter()
                    .filter(|n| !expected.universe.contains(n)),
            );
        }
        r
    } else {
        expected.selected.iter().collect()
    };
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|n| !recorded.selected.contains_key(n.as_str()))
        .map(|n| n.as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the recorded package selection omits {} package(s) trunk's selector chose: {}",
        missing.len(),
        missing.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(mode: &str, names: &[&str]) -> PackageSelection {
        PackageSelection {
            mode: mode.into(),
            reason: String::new(),
            selected: names.iter().map(|n| (n.to_string(), "r".into())).collect(),
            skipped: BTreeMap::new(),
            symbol_selection: None,
        }
    }

    fn exp(all: bool, universe: &[&str], selected: &[&str]) -> ExpectedPackages {
        ExpectedPackages {
            universe: universe.iter().map(|s| s.to_string()).collect(),
            all,
            selected: selected.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn a_scoped_record_that_omits_a_chosen_package_is_refused_by_name() {
        let e = exp(false, &["a", "b", "c"], &["a", "b"]);
        let err = verify_package_selection(&e, &rec("scoped", &["a"])).unwrap_err();
        assert!(
            err.contains("omits 1 package(s)") && err.ends_with(": b"),
            "{err}"
        );
        assert!(verify_package_selection(&e, &rec("scoped", &["a", "b"])).is_ok());
        // More than trunk chose is fine.
        assert!(verify_package_selection(&e, &rec("scoped", &["a", "b", "c"])).is_ok());
    }

    #[test]
    fn an_empty_record_is_refused_when_trunk_selects_everything() {
        let e = exp(true, &["a", "b"], &[]);
        let err = verify_package_selection(&e, &rec("scoped", &[])).unwrap_err();
        assert!(err.contains("a, b"), "{err}");
        assert!(verify_package_selection(&e, &rec("all", &["a", "b"])).is_ok());
        assert!(verify_package_selection(&e, &rec("all", &["a"])).is_err());
    }

    #[test]
    fn a_full_record_need_not_list_the_names_outside_the_universe() {
        let e = exp(false, &["a", "b"], &["a", "cdp-runner"]);
        assert!(verify_package_selection(&e, &rec("all", &["a", "b"])).is_ok());
        assert!(verify_package_selection(&e, &rec("scoped", &["a"])).is_err());
    }

    #[test]
    fn a_report_selection_key_parses_and_prints() {
        let json = r#"{"mode":"scoped","reason":"","selected":{"a":"changed: a/x.rs"},
            "skipped":{"b":"nothing reached it"}}"#;
        let s: PackageSelection = serde_json::from_str(json).unwrap();
        let lines = PackageSelection::lines(Some(&s));
        assert_eq!(
            lines[0],
            "package selection: scoped (1 selected, 1 skipped)"
        );
        assert_eq!(lines[1], "selected a: changed: a/x.rs");
        assert_eq!(lines[2], "skipped b: nothing reached it");
        assert!(PackageSelection::lines(None)[0].contains("every package assumed"));
    }
}
