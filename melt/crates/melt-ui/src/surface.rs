//! Role-scoped surface serving.
//!
//! Generates and serves a presentation surface tailored to an actor's bound role.
//! Affordances and actions not granted to the role are pruned from the surface tree,
//! ensuring a company sees a surface scoped to each person's role (milestone M8,
//! customer outcome 1 in `docs/engineering-strategy.md` section 7).

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authority::{ActionDef, Authority};

/// Target surface display class (`chord/schema.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SurfaceClass {
    Desktop,
    Mobile,
}

impl SurfaceClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            SurfaceClass::Desktop => "desktop",
            SurfaceClass::Mobile => "mobile",
        }
    }
}

/// A surface scoped to a specific role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleScopedSurface {
    pub role: String,
    pub surface_class: SurfaceClass,
    pub surface: Value,
    pub offered_actions: Vec<ActionDef>,
    pub all_roles: Vec<String>,
}

/// Errors occurring during surface scoping and serving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceError {
    UnknownRole(String),
    MissingSurface(String),
    InvalidSurfaceNode(String),
}

impl fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SurfaceError::UnknownRole(role) => write!(f, "role '{role}' is not declared in spec"),
            SurfaceError::MissingSurface(class) => {
                write!(f, "spec does not contain surface for '{class}'")
            }
            SurfaceError::InvalidSurfaceNode(msg) => write!(f, "invalid surface node: {msg}"),
        }
    }
}

impl std::error::Error for SurfaceError {}

/// Scope a domain spec's surface to the grants held by `role`.
pub fn scope_surface(
    spec: &Value,
    authority: &Authority,
    role: &str,
    surface_class: SurfaceClass,
) -> Result<RoleScopedSurface, SurfaceError> {
    if !authority.has_role(role) {
        return Err(SurfaceError::UnknownRole(role.to_string()));
    }

    let class_key = surface_class.as_str();
    let surface_val = spec
        .pointer(&format!("/surfaces/{class_key}"))
        .ok_or_else(|| SurfaceError::MissingSurface(class_key.to_string()))?;

    let scoped_node = scope_node(surface_val, authority, role).unwrap_or_else(|| {
        serde_json::json!({
            "component": "placeholder",
            "props": { "label": "No accessible content" }
        })
    });

    let offered_actions = authority.granted_actions(role);
    let all_roles = authority.role_names();

    Ok(RoleScopedSurface {
        role: role.to_string(),
        surface_class,
        surface: scoped_node,
        offered_actions,
        all_roles,
    })
}

/// Recursively scope a surface node for a role.
/// Returns `None` if the node itself is an action affordance not granted to `role`.
fn scope_node(node: &Value, authority: &Authority, role: &str) -> Option<Value> {
    let mut obj = node.as_object()?.clone();

    let comp = obj.get("component").and_then(Value::as_str);

    // If this node is an action component, check if its action is granted
    if comp == Some("action") {
        let action_name = obj
            .get("action")
            .and_then(Value::as_str)
            .or_else(|| node.pointer("/props/action").and_then(Value::as_str));

        if let Some(act) = action_name {
            if !authority.is_action_granted(role, act) {
                // Prune ungranted action component completely
                return None;
            }
        }
    }

    // If a non-action component has an action attached, strip it if ungranted
    if let Some(act) = obj.get("action").and_then(Value::as_str) {
        if !authority.is_action_granted(role, act) {
            obj.remove("action");
        }
    }

    // If props has a rowAction, strip it if ungranted
    if let Some(props_val) = obj.get_mut("props") {
        if let Some(props_obj) = props_val.as_object_mut() {
            if let Some(row_action) = props_obj.get("rowAction").and_then(Value::as_str) {
                if !authority.is_action_granted(role, row_action) {
                    props_obj.remove("rowAction");
                }
            }
        }
    }

    // Recursively scope children
    if let Some(children_val) = obj.get("children") {
        if let Some(children_arr) = children_val.as_array() {
            let mut scoped_children = Vec::new();
            for child in children_arr {
                if let Some(scoped_child) = scope_node(child, authority, role) {
                    scoped_children.push(scoped_child);
                }
            }
            obj.insert("children".into(), Value::Array(scoped_children));
        }
    }

    Some(Value::Object(obj))
}
