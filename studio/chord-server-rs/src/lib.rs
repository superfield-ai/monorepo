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

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: validate `spec` against the full chord/schema.json
// with a real JSON Schema validator (compiled once, passed in beside the registries) so additionalProperties, the banned
// control-flow keys such as `script`, and prop value types fail as `schema`; keep the version-skew and unknown-component
// or unknown-capability kinds on top (SUITE-5). Every caller (server.rs validate_handler, vamp.rs run_checks) changes with it.
// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: new signature
// `pub fn validate_spec(spec: &Value, schema: &Validator, known_components: &BTreeSet<String>, known_capabilities: &BTreeSet<String>) -> Observation`;
// the server.rs caller, the vamp.rs caller and the tests in this module change with it.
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
    known_components: &BTreeSet<String>,
    known_capabilities: &BTreeSet<String>,
) -> Observation {
    let mut kinds: BTreeSet<DiagnosticKind> = BTreeSet::new();
    let mut schema_ok = true;

    // chord/schema.json top-level `required`: ["name", "runtimeVersion", "entities", "surfaces"]
    for field in ["name", "runtimeVersion", "entities", "surfaces"] {
        if spec.get(field).is_none() {
            schema_ok = false;
        }
    }

    // runtimeVersion: enum ["1"], with the version-skew carve-out (§5.1.1).
    match spec.get("runtimeVersion") {
        None => {}              // already recorded as a `required` failure above
        Some(Value::Null) => {} // carve-out: null never emits version-skew
        Some(Value::String(s)) if s.is_empty() => {} // carve-out: empty string
        Some(Value::String(s)) => {
            if s != "1" {
                schema_ok = false;
                kinds.insert(DiagnosticKind::VersionSkew);
            }
        }
        Some(_) => {
            // Non-string runtimeVersion violates the schema's `type: "string"`.
            schema_ok = false;
        }
    }

    // entities: minItems 1
    match spec.get("entities") {
        Some(Value::Array(entities)) if entities.is_empty() => schema_ok = false,
        Some(Value::Array(_)) => {}
        Some(_) => schema_ok = false,
        None => {}
    }

    // surfaces.desktop required + recursive componentName check.
    if let Some(surfaces) = spec.get("surfaces") {
        if surfaces.get("desktop").is_none() {
            schema_ok = false;
        }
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

    fn schema_json() -> Value {
        serde_json::json!({
            "$defs": {
                "componentName": {
                    "enum": ["container", "text", "form", "field"]
                }
            }
        })
    }

    fn capabilities_json() -> Value {
        serde_json::json!({
            "capabilities": [
                { "token": "entity.save" },
                { "token": "view.navigate" }
            ]
        })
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

    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: every validate_spec call in this module passes the
    // compiled schema once the signature changes; add `reject_on_script_key`, `reject_on_extra_property` and
    // `reject_on_bad_prop_type` beside these.
    #[test]
    fn accept_on_valid_spec() {
        let components = component_registry(&schema_json());
        let capabilities = capability_registry(&capabilities_json());
        let observed = validate_spec(&valid_spec(), &components, &capabilities);
        assert_eq!(observed, Observation::accept());
    }

    #[test]
    fn missing_runtime_version_emits_schema_only_carve_out() {
        let components = component_registry(&schema_json());
        let capabilities = capability_registry(&capabilities_json());
        let mut spec = valid_spec();
        spec.as_object_mut().unwrap().remove("runtimeVersion");

        let observed = validate_spec(&spec, &components, &capabilities);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> = [DiagnosticKind::Schema].into_iter().collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn wrong_runtime_version_emits_schema_and_version_skew() {
        let components = component_registry(&schema_json());
        let capabilities = capability_registry(&capabilities_json());
        let mut spec = valid_spec();
        spec["runtimeVersion"] = serde_json::json!("2");

        let observed = validate_spec(&spec, &components, &capabilities);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::VersionSkew]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn unknown_component_emits_schema_and_unknown_component() {
        let components = component_registry(&schema_json());
        let capabilities = capability_registry(&capabilities_json());
        let mut spec = valid_spec();
        spec["surfaces"]["desktop"]["component"] = serde_json::json!("spaceship");

        let observed = validate_spec(&spec, &components, &capabilities);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::UnknownComponent]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }

    #[test]
    fn unknown_capability_emits_schema_and_unknown_capability() {
        let components = component_registry(&schema_json());
        let capabilities = capability_registry(&capabilities_json());
        let mut spec = valid_spec();
        spec["actions"] = serde_json::json!([
            { "name": "doSomething", "capability": "not.a.real.token" }
        ]);

        let observed = validate_spec(&spec, &components, &capabilities);
        assert_eq!(observed.verdict, Verdict::Reject);
        let expected: BTreeSet<DiagnosticKind> =
            [DiagnosticKind::Schema, DiagnosticKind::UnknownCapability]
                .into_iter()
                .collect();
        assert_eq!(observed.diagnostic_kinds, expected);
    }
}
