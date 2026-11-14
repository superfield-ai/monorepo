//! Chord domain spec validator conforming to runtimeVersion 1.
//!
//! Validates a domain spec (JSON) against the frozen `chord/schema.json` and
//! `chord/capabilities.json` contract.
//!
//! Conformance rules (per `chord/conformance/VECTOR-FORMAT.md` §5.1):
//! 1. Empty/missing `runtimeVersion` carve-out: absent, `null`, or empty-string
//!    `runtimeVersion` emits `schema` only, never `version-skew`.
//! 2. Any other value not equal to `"1"` emits both `schema` and `version-skew`.
//! 3. Component names not present in `known_components` emit `unknown-component` and `schema`.
//! 4. Capability tokens not present in `known_capabilities` emit `unknown-capability` and `schema`.
//! 5. Prohibited expressions / control-flow keys violate `safeKey` and emit `schema`.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pin::{
    verify_contract_pin, verify_embedded_pin, PinError, EMBEDDED_CAPABILITIES_JSON,
    EMBEDDED_SCHEMA_JSON,
};

/// The accept/reject verdict observed for a domain spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Accept,
    Reject,
}

/// The normative diagnostic vocabulary (`chord/conformance/VECTOR-FORMAT.md` §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiagnosticKind {
    Schema,
    UnknownComponent,
    UnknownCapability,
    MissingBinding,
    VersionSkew,
}

/// The observation emitted for a domain spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub verdict: Verdict,
    #[serde(rename = "diagnosticKinds")]
    pub diagnostic_kinds: BTreeSet<DiagnosticKind>,
}

impl Observation {
    pub fn accept() -> Self {
        Observation {
            verdict: Verdict::Accept,
            diagnostic_kinds: BTreeSet::new(),
        }
    }

    pub fn from_kinds(kinds: BTreeSet<DiagnosticKind>) -> Self {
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

/// Forbidden property and control flow names (`chord/schema.json` `$defs.safeKey.not.enum`).
const FORBIDDEN_SAFE_KEYS: [&str; 19] = [
    "if",
    "cond",
    "condition",
    "loop",
    "for",
    "each",
    "while",
    "when",
    "then",
    "else",
    "switch",
    "case",
    "expr",
    "expression",
    "script",
    "eval",
    "compute",
    "fn",
    "exec",
];

/// Extract the known `componentName` enum from a parsed `schema.json`.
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

/// Extract the known capability tokens from a parsed `capabilities.json`.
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

/// Extract the privileged capability tokens from a parsed `capabilities.json`.
pub fn privileged_capabilities(capabilities_json: &Value) -> BTreeSet<String> {
    capabilities_json
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let privileged = entry
                        .get("privileged")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if privileged {
                        entry.get("token").and_then(Value::as_str).map(String::from)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Validate a domain spec against the pinned runtimeVersion 1 contract.
pub fn validate_spec(
    spec: &Value,
    known_components: &BTreeSet<String>,
    known_capabilities: &BTreeSet<String>,
) -> Observation {
    let mut kinds: BTreeSet<DiagnosticKind> = BTreeSet::new();
    let mut schema_ok = true;

    // Top-level `additionalProperties: false`.
    if let Some(obj) = spec.as_object() {
        const TOP_LEVEL_KEYS: [&str; 8] = [
            "name",
            "runtimeVersion",
            "entities",
            "session",
            "views",
            "surfaces",
            "actions",
            "roles",
        ];
        if obj.keys().any(|k| !TOP_LEVEL_KEYS.contains(&k.as_str())) {
            schema_ok = false;
        }
    }

    // Top-level required fields: ["name", "runtimeVersion", "entities", "surfaces"]
    for field in ["name", "runtimeVersion", "entities", "surfaces"] {
        if spec.get(field).is_none() {
            schema_ok = false;
        }
    }

    if let Some(name) = spec.get("name") {
        match name {
            Value::String(s) if s.is_empty() => schema_ok = false,
            Value::String(_) => {}
            _ => schema_ok = false,
        }
    }

    // runtimeVersion check with §5.1.1 carve-out:
    // absent, null, or empty string never emits version-skew (schema failure only).
    match spec.get("runtimeVersion") {
        None => {}
        Some(Value::Null) => {}
        Some(Value::String(s)) if s.is_empty() => {}
        Some(Value::String(s)) => {
            if s != "1" {
                schema_ok = false;
                kinds.insert(DiagnosticKind::VersionSkew);
            }
        }
        Some(_) => {
            schema_ok = false;
        }
    }

    // entities: array with minItems 1
    match spec.get("entities") {
        Some(Value::Array(entities)) if entities.is_empty() => schema_ok = false,
        Some(Value::Array(entities)) => {
            for entity in entities {
                if !validate_entity(entity) {
                    schema_ok = false;
                }
            }
        }
        Some(_) => schema_ok = false,
        None => {}
    }

    // surfaces: required desktop + mobile (if present)
    if let Some(surfaces) = spec.get("surfaces") {
        if surfaces.get("desktop").is_none() {
            schema_ok = false;
        }
        for surface_key in ["desktop", "mobile"] {
            if let Some(node) = surfaces.get(surface_key) {
                if !validate_surface_node(node, known_components, &mut kinds) {
                    schema_ok = false;
                }
            }
        }
    }

    // actions: array of action objects
    if let Some(actions_val) = spec.get("actions") {
        match actions_val {
            Value::Array(actions) => {
                for action in actions {
                    if let Some(obj) = action.as_object() {
                        if obj.get("name").and_then(Value::as_str).is_none() {
                            schema_ok = false;
                        }
                        if let Some(cap) = obj.get("capability").and_then(Value::as_str) {
                            if !known_capabilities.contains(cap) {
                                schema_ok = false;
                                kinds.insert(DiagnosticKind::UnknownCapability);
                            }
                        } else {
                            schema_ok = false;
                        }
                    } else {
                        schema_ok = false;
                    }
                }
            }
            _ => {
                schema_ok = false;
            }
        }
    }

    // roles: object mapping role name to array of action/view strings
    if let Some(roles_val) = spec.get("roles") {
        match roles_val {
            Value::Object(map) => {
                for (_, granted) in map {
                    if !granted.is_array() {
                        schema_ok = false;
                    }
                }
            }
            _ => schema_ok = false,
        }
    }

    if !schema_ok {
        kinds.insert(DiagnosticKind::Schema);
    }

    Observation::from_kinds(kinds)
}

fn validate_entity(entity: &Value) -> bool {
    let Some(obj) = entity.as_object() else {
        return false;
    };
    if obj.get("name").and_then(Value::as_str).is_none() {
        return false;
    }
    matches!(obj.get("fields"), Some(Value::Array(fields)) if !fields.is_empty())
}

fn validate_surface_node(
    node: &Value,
    known_components: &BTreeSet<String>,
    kinds: &mut BTreeSet<DiagnosticKind>,
) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };

    let mut ok = true;

    // `additionalProperties: false` on a node.
    const NODE_KEYS: [&str; 5] = ["component", "props", "bind", "action", "children"];
    if obj.keys().any(|k| !NODE_KEYS.contains(&k.as_str())) {
        ok = false;
    }

    // Check forbidden control flow keys on the node itself
    for forbidden in FORBIDDEN_SAFE_KEYS {
        if obj.contains_key(forbidden) {
            ok = false;
        }
    }

    // Check component
    if let Some(comp_val) = obj.get("component") {
        if let Some(comp_name) = comp_val.as_str() {
            if !known_components.contains(comp_name) {
                ok = false;
                kinds.insert(DiagnosticKind::UnknownComponent);
            }
        } else {
            ok = false;
        }
    } else {
        ok = false;
    }

    // Check props safeKey
    if let Some(props_val) = obj.get("props") {
        if let Some(props_obj) = props_val.as_object() {
            for (key, value) in props_obj {
                if FORBIDDEN_SAFE_KEYS.contains(&key.as_str()) {
                    ok = false;
                }
                // A prop is a string, number, boolean, or an array of those.
                let scalar = |v: &Value| v.is_string() || v.is_number() || v.is_boolean();
                let typed = match value {
                    Value::Array(items) => items.iter().all(scalar),
                    other => scalar(other),
                };
                if !typed {
                    ok = false;
                }
            }
        } else {
            ok = false;
        }
    }

    // Check children recursively
    if let Some(children_val) = obj.get("children") {
        if let Some(children) = children_val.as_array() {
            for child in children {
                if !validate_surface_node(child, known_components, kinds) {
                    ok = false;
                }
            }
        } else {
            ok = false;
        }
    }

    ok
}

/// A pre-loaded validator with cached component and capability registries.
#[derive(Debug, Clone)]
pub struct Validator {
    pub known_components: BTreeSet<String>,
    pub known_capabilities: BTreeSet<String>,
    pub privileged_capabilities: BTreeSet<String>,
}

impl Validator {
    /// Load the validator from the embedded pinned contract artifacts.
    pub fn load_embedded() -> Result<Self, PinError> {
        verify_embedded_pin()?;
        let schema_json: Value =
            serde_json::from_str(EMBEDDED_SCHEMA_JSON).map_err(|err| PinError::Parse {
                path: "schema.json".into(),
                message: err.to_string(),
            })?;
        let capabilities_json: Value =
            serde_json::from_str(EMBEDDED_CAPABILITIES_JSON).map_err(|err| PinError::Parse {
                path: "capabilities.json".into(),
                message: err.to_string(),
            })?;

        let known_components = component_registry(&schema_json);
        let known_capabilities = capability_registry(&capabilities_json);
        let privileged_capabilities = privileged_capabilities(&capabilities_json);

        Ok(Validator {
            known_components,
            known_capabilities,
            privileged_capabilities,
        })
    }

    /// Load the validator from a directory holding `schema.json` and `capabilities.json`.
    pub fn from_contract_dir(path: &Path) -> Result<Self, PinError> {
        verify_contract_pin(path)?;
        let schema_bytes = std::fs::read(path.join("schema.json")).map_err(|err| PinError::Io {
            path: path.join("schema.json"),
            message: err.to_string(),
        })?;
        let capabilities_bytes =
            std::fs::read(path.join("capabilities.json")).map_err(|err| PinError::Io {
                path: path.join("capabilities.json"),
                message: err.to_string(),
            })?;

        let schema_json: Value =
            serde_json::from_slice(&schema_bytes).map_err(|err| PinError::Parse {
                path: path.join("schema.json"),
                message: err.to_string(),
            })?;
        let capabilities_json: Value =
            serde_json::from_slice(&capabilities_bytes).map_err(|err| PinError::Parse {
                path: path.join("capabilities.json"),
                message: err.to_string(),
            })?;

        let known_components = component_registry(&schema_json);
        let known_capabilities = capability_registry(&capabilities_json);
        let privileged_capabilities = privileged_capabilities(&capabilities_json);

        Ok(Validator {
            known_components,
            known_capabilities,
            privileged_capabilities,
        })
    }

    /// Validate a domain spec.
    pub fn validate(&self, spec: &Value) -> Observation {
        validate_spec(spec, &self.known_components, &self.known_capabilities)
    }

    /// Check whether a capability token is privileged.
    pub fn is_privileged(&self, token: &str) -> bool {
        self.privileged_capabilities.contains(token)
    }
}
