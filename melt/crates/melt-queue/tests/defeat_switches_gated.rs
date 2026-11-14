//! No release build exports a defeat switch (MELT-N-9). Every switch that turns a production check off is compiled
//! only under `cfg(test)` or the `defeat` feature. A release-profile build of the crate has no symbol for it.
//!
//! This reads `src/api.rs` and requires the gate on the line above each switch's doc comment. It does not build a
//! release binary. The release evidence is `nm` on a `--release` build of the lib, recorded in the feature handoff.

const GATE: &str = r#"#[cfg(any(test, feature = "defeat"))]"#;

/// The setters that flip a production check or simulate an outage. Add a new switch here when one is written.
const SWITCHES: [&str; 6] = [
    "set_enforce_caller_binding",
    "set_payload_bound_check",
    "set_payload_claim_recheck",
    "set_payload_read_claim_check",
    "set_wake_reconnect_query",
    "set_wake_outage",
];

/// The gate of `fn_name` in `source`: the attribute lines between the previous item and the `pub fn`, doc comments
/// skipped. `None` when the function is not there.
fn attributes_of(source: &str, fn_name: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = source.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&format!("pub fn {fn_name}(")))?;
    let mut attrs = Vec::new();
    for l in lines[..at].iter().rev() {
        let t = l.trim();
        if t.starts_with("///") {
            continue;
        }
        if t.starts_with("#[") {
            attrs.push(t.to_string());
            continue;
        }
        break;
    }
    Some(attrs)
}

/// The names of every `pub fn set_*` in `source` that takes a bool: the shape of a switch.
fn public_bool_setters(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|l| {
            let t = l.trim_start().strip_prefix("pub fn set_")?;
            let (name, rest) = t.split_once('(')?;
            rest.contains(": bool)").then(|| format!("set_{name}"))
        })
        .collect()
}

#[test]
fn every_defeat_switch_is_compiled_only_under_test_or_the_defeat_feature() {
    let source = include_str!("../src/api.rs");
    for name in SWITCHES {
        let attrs = attributes_of(source, name)
            .unwrap_or_else(|| panic!("{name} is gone: update SWITCHES"));
        assert!(
            attrs.iter().any(|a| a == GATE),
            "{name} is public in a release build: it needs {GATE}"
        );
    }
}

#[test]
fn a_new_public_bool_setter_is_a_listed_switch() {
    let source = include_str!("../src/api.rs");
    for name in public_bool_setters(source) {
        assert!(
            SWITCHES.contains(&name.as_str()),
            "{name} takes a bool: gate it behind the defeat feature and list it in SWITCHES, or this test names why not"
        );
    }
}

#[test]
fn the_defeat_feature_is_off_by_default_and_never_default_enabled() {
    let manifest = include_str!("../Cargo.toml");
    assert!(
        manifest.contains("\ndefeat = []"),
        "the named test feature exists"
    );
    assert!(
        !manifest.contains("default = ["),
        "no default feature set may switch the defeat feature on"
    );
}
