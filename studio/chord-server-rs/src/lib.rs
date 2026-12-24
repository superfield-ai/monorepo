//! chord-server-rs — an independent Rust validator for the frozen `chord/`
//! contract.
//!
//! This crate proves, at the verdict level (D2 in `chord/REFACTOR-PLAN.md`),
//! that Chord is a real cross-language contract and not just one codebase:
//! it reads `chord/schema.json` and `chord/capabilities.json` from disk and
//! reproduces the accept/reject verdict + diagnostic-kind SET the reference
//! TypeScript validator (`chord-runtime-js/validator.js`) would observe for the same spec
//! — while sharing zero code, and zero import surface, with the TS/JS tree
//! (see `chord/conformance/VECTOR-FORMAT.md` §5 for the exact contract this
//! crate must reproduce, including the version-skew carve-out in §5.1).
//!
//! Issue #72 builds on this validator: [`server`] (axum + tokio-tungstenite)
//! and [`session`] implement chord/frames.md's normative `/ws` framework
//! core on top of it, reusing [`validate_spec`] for the additive
//! `POST /chord/validate` verdict endpoint rather than re-deriving it.
//!
//! Public API:
//! - [`Verdict`] / [`DiagnosticKind`] — the frozen observation vocabulary.
//! - [`Observation`] — what a conformant implementation emits for one spec.
//! - [`component_registry`] / [`capability_registry`] — extract the known
//!   component names / capability tokens from the frozen contract artifacts.
//! - [`validate_spec`] — the validator entrypoint.
//! - [`session`] — the authoritative in-session state + authority gate.
//! - [`server`] — the axum HTTP + `/ws` boot.
//! - [`path_contain`] — the shared containment guard.
//! - [`pin`] — the check that `chord/` is exactly the pinned `runtimeVersion` 1.
//! - [`ticket`] — the app-signed join ticket that carries a connection's role.
//! - [`vamp`] — the publication checks a surface passes before Studio publishes it.

use std::collections::BTreeSet;

use jsonschema::Validator;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod path_contain;
pub mod pin;
pub mod server;
pub mod session;
pub mod ticket;
pub mod vamp;

/// The accept/reject verdict a conformant implementation observes for a spec
/// (assertion class `a`, `chord/conformance/VECTOR-FORMAT.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Accept,
    Reject,
}

/// The frozen five-kind diagnostic vocabulary (`docs/protocol.md` §5;
/// `chord/conformance/VECTOR-FORMAT.md` §2.2). No other kind may appear in a
/// conformant observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiagnosticKind {
    Schema,
    UnknownComponent,
    UnknownCapability,
    MissingBinding,
    VersionSkew,
}

/// What a conformant implementation emits for one spec, at the verdict level
/// (classes `a` + `b` only — a pure verdict engine omits accessibility,
/// capability-intent, and propagation per
/// `chord/conformance/VECTOR-FORMAT.md` §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub verdict: Verdict,
    #[serde(rename = "diagnosticKinds")]
    pub diagnostic_kinds: BTreeSet<DiagnosticKind>,
}

impl Observation {
    fn accept() -> Self {
        Observation {
            verdict: Verdict::Accept,
            diagnostic_kinds: BTreeSet::new(),
        }
    }

    fn from_kinds(kinds: BTreeSet<DiagnosticKind>) -> Self {
        if kinds.is_empty() {
            Observation::accept()
        } else {
            Observation {
                verdict: Verdict::Reject,
                diagnostic_kinds: kinds,
            }
        }
    }
}

/// Extract the known `componentName` enum from a parsed `chord/schema.json`
/// (`$defs.componentName.enum`). Returns an empty set if the pointer is
/// absent or malformed rather than panicking — an empty registry simply
/// means every component name is reported unknown, never a false accept.
pub fn component_registry(schema_json: &Value) -> BTreeSet<String> {
    schema_json
        .pointer("/$defs/componentName/enum")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Extract the known capability tokens from a parsed `chord/capabilities.json`
/// (`capabilities[].token`).
pub fn capability_registry(capabilities_json: &Value) -> BTreeSet<String> {
    capabilities_json
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("token").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Validate a parsed domain spec against the frozen `chord/` contract and
/// return the [`Observation`] a conformant implementation must produce.
///
/// Reproduces, at the verdict level, the two load-bearing reference behaviors
/// spelled out in `chord/conformance/VECTOR-FORMAT.md` §5.1:
///
/// 1. The empty/missing-`runtimeVersion` carve-out: an absent, `null`, or
///    empty-string `runtimeVersion` never emits `version-skew` (it is already
///    a `schema` failure via `required`); any other value not equal to `"1"`
///    emits `version-skew` in addition to `schema` (the schema also
///    constrains `runtimeVersion` to `enum: ["1"]`).
/// 2. The semantic checks that add kinds beyond schema shape: `component`
///    names not present in `known_components` emit `unknown-component`
///    (`schema` too, since the schema's `componentName` is itself an enum);
///    action `capability` tokens not present in `known_capabilities` emit
///    `unknown-capability` likewise.
///
/// The verdict is `accept` iff the resulting diagnostic-kind set is empty.
pub fn validate_spec(
    spec: &Value,
    schema: &Validator,
    known_components: &BTreeSet<String>,
    known_capabilities: &BTreeSet<String>,
) -> Observation {
    let mut kinds: BTreeSet<DiagnosticKind> = BTreeSet::new();
    // The whole of chord/schema.json: required keys, additionalProperties,
    // the banned control-flow keys (`script`, `if`, ...), prop value types,
    // patterns and enums. Nothing here re-derives a fact the schema holds.
    let mut schema_ok = schema.is_valid(spec);

    // runtimeVersion: the version-skew carve-out (§5.1.1). An absent, null
    // or empty runtimeVersion is a `schema` failure only; any other
    // non-"1" string also emits `version-skew`.
    if let Some(Value::String(s)) = spec.get("runtimeVersion") {
        if !s.is_empty() && s != "1" {
            schema_ok = false;
            kinds.insert(DiagnosticKind::VersionSkew);
        }
    }

    // Every surface component must be a known one (`unknown-component`).
    if let Some(surfaces) = spec.get("surfaces") {
        for surface_key in ["desktop", "mobile"] {
            if let Some(node) = surfaces.get(surface_key) {
                if !all_components_known(node, known_components) {
                    schema_ok = false;
                    kinds.insert(DiagnosticKind::UnknownComponent);
                }
            }
        }
    }

    // actions[].capability must be a token in chord/capabilities.json.
    if let Some(Value::Array(actions)) = spec.get("actions") {
        for action in actions {
            if let Some(Value::String(capability)) = action.get("capability") {
                if !known_capabilities.contains(capability) {
                    schema_ok = false;
                    kinds.insert(DiagnosticKind::UnknownCapability);
                }
            }
        }
    }

    if !schema_ok {
        kinds.insert(DiagnosticKind::Schema);
    }

    Observation::from_kinds(kinds)
}

/// Compile `chord/schema.json` once. A schema that does not compile is an
/// error at boot, never a silent accept.
pub fn compile_schema(schema_json: &Value) -> Result<Validator, String> {
    jsonschema::validator_for(schema_json)
        .map_err(|err| format!("chord/schema.json does not compile: {err}"))
}

/// Recursively check that every `component` on a surface node (and its
/// `children`) is present in `known_components`.
fn all_components_known(node: &Value, known_components: &BTreeSet<String>) -> bool {
    let mut ok = true;
    if let Some(Value::String(component)) = node.get("component") {
        if !known_components.contains(component) {
            ok = false;
        }
    }
    if let Some(Value::Array(children)) = node.get("children") {
        for child in children {
            if !all_components_known(child, known_components) {
                ok = false;
            }
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord_json(name: &str) -> Value {
        let path = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .parent()
            .expect("under studio/")
            .join("chord")
            .join(name);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        serde_json::from_str(&raw).expect("chord json parses")
    }

    fn schema_json() -> Value {
        chord_json("schema.json")
    }

    fn capabilities_json() -> Value {
        chord_json("capabilities.json")
    }

    fn observe(spec: &Value) -> Observation {
        let schema = compile_schema(&schema_json()).expect("schema compiles");
        validate_spec(
            spec,
            &schema,
            &component_registry(&schema_json()),
            &capability_registry(&capabilities_json()),
        )
    }

    fn valid_spec() -> Value {
        serde_json::json!({
            "name": "unit-test-spec",
            "runtimeVersion": "1",
            "entities": [{ "name": "Doc", "fields": [{ "name": "id", "type": "id" }] }],
            "surfaces": {
                "desktop": { "component": "text", "props": { "text": "hello" } }
            }
        })
    }

    #[test]
    fn accept_on_valid_spec() {
        let observed = observe(&valid_spec());
        assert_eq!(observed, Observation::accept());
    }

    #[test]
    fn missing_runtime_version_emits_schema_only_carve_out() {
        let mut spec = valid_spec();
        spec.as_object_mut().unwrap().remove("runtimeVersion");

        let observed = observe(&spec);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> = [DiagnosticKind::Schema].into_iter().collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn wrong_runtime_version_emits_schema_and_version_skew() {
        let mut spec = valid_spec();
        spec["runtimeVersion"] = serde_json::json!("2");

        let observed = observe(&spec);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::VersionSkew]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn unknown_component_emits_schema_and_unknown_component() {
        let mut spec = valid_spec();
        spec["surfaces"]["desktop"]["component"] = serde_json::json!("spaceship");

        let observed = observe(&spec);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::UnknownComponent]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn unknown_capability_emits_schema_and_unknown_capability() {
        let mut spec = valid_spec();
        spec["actions"] = serde_json::json!([
            { "name": "doSomething", "capability": "not.a.real.token" }
        ]);

        let observed = observe(&spec);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::UnknownCapability]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    fn expect_schema_reject(spec: &Value) {
        let observed = observe(spec);
        let expected: BTreeSet<DiagnosticKind> = [DiagnosticKind::Schema].into_iter().collect();
        assert_eq!(observed.verdict, Verdict::Reject, "{spec}");
        assert_eq!(observed.diagnostic_kinds, expected, "{spec}");
    }

    #[test]
    fn reject_on_script_key() {
        let mut spec = valid_spec();
        spec["surfaces"]["desktop"]["script"] = serde_json::json!("alert(1)");
        expect_schema_reject(&spec);
        let mut spec = valid_spec();
        spec["surfaces"]["desktop"]["props"] = serde_json::json!({ "script": "x" });
        expect_schema_reject(&spec);
    }

    #[test]
    fn reject_on_extra_property() {
        let mut spec = valid_spec();
        spec["surprise"] = serde_json::json!(true);
        expect_schema_reject(&spec);
    }

    #[test]
    fn reject_on_bad_prop_type() {
        let mut spec = valid_spec();
        spec["surfaces"]["desktop"]["props"] =
            serde_json::json!({ "text": { "nested": "object" } });
        expect_schema_reject(&spec);
    }
}
