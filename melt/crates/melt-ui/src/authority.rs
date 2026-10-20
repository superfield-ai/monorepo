//! Authoritative in-session authority gate (Chord frames.md §6, §10).
//!
//! Authority is frozen from the BASELINE spec at session construction and is
//! NEVER re-derived from the mutable active spec. A hostile seed or spec mutation
//! can reshape surfaces but can NEVER widen authorization (constraint C6).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A declared action in the domain spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDef {
    pub name: String,
    pub capability: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    pub privileged: bool,
}

/// The frozen authorization policy derived from the baseline domain spec.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
    /// Maps role name to list of granted action (or view) names.
    pub roles: BTreeMap<String, Vec<String>>,
    /// Declared action definitions from the baseline spec.
    pub actions: Vec<ActionDef>,
}

/// Errors occurring during authority extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorityError {
    MissingRoles,
    InvalidRoles(String),
    InvalidActions(String),
}

impl fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthorityError::MissingRoles => write!(f, "spec is missing 'roles' definition"),
            AuthorityError::InvalidRoles(msg) => write!(f, "invalid roles in spec: {msg}"),
            AuthorityError::InvalidActions(msg) => write!(f, "invalid actions in spec: {msg}"),
        }
    }
}

impl std::error::Error for AuthorityError {}

impl Authority {
    /// Extract frozen authority from a baseline domain spec.
    pub fn from_spec(
        spec: &Value,
        privileged_caps: &BTreeSet<String>,
    ) -> Result<Self, AuthorityError> {
        let mut roles: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(roles_val) = spec.get("roles") {
            let obj = roles_val
                .as_object()
                .ok_or_else(|| AuthorityError::InvalidRoles("roles must be an object".into()))?;
            for (role_name, actions_val) in obj {
                let arr = actions_val.as_array().ok_or_else(|| {
                    AuthorityError::InvalidRoles(format!("role '{role_name}' must be an array"))
                })?;
                let list: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                roles.insert(role_name.clone(), list);
            }
        }

        let mut actions: Vec<ActionDef> = Vec::new();
        if let Some(actions_val) = spec.get("actions") {
            let arr = actions_val
                .as_array()
                .ok_or_else(|| AuthorityError::InvalidActions("actions must be an array".into()))?;
            for action_val in arr {
                let obj = action_val.as_object().ok_or_else(|| {
                    AuthorityError::InvalidActions("action entry must be an object".into())
                })?;
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AuthorityError::InvalidActions("action missing name".into()))?
                    .to_string();
                let capability = obj
                    .get("capability")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AuthorityError::InvalidActions("action missing capability".into())
                    })?
                    .to_string();
                let entity = obj.get("entity").and_then(Value::as_str).map(String::from);
                let privileged = privileged_caps.contains(&capability);
                actions.push(ActionDef {
                    name,
                    capability,
                    entity,
                    privileged,
                });
            }
        }

        Ok(Authority { roles, actions })
    }

    /// Pure, deterministic, deny-by-default capability check (`chord/frames.md` §6.2).
    ///
    /// Returns `true` iff the authority declares an action that:
    /// 1. carries `required_capability`
    /// 2. is granted to `role`
    pub fn is_allowed(&self, role: &str, required_capability: &str) -> bool {
        let Some(granted) = self.roles.get(role) else {
            return false;
        };
        for action in &self.actions {
            if action.capability == required_capability && granted.iter().any(|g| g == &action.name)
            {
                return true;
            }
        }
        false
    }

    /// Check if a specific named action is granted to `role`.
    pub fn is_action_granted(&self, role: &str, action_name: &str) -> bool {
        let Some(granted) = self.roles.get(role) else {
            return false;
        };
        granted.iter().any(|g| g == action_name)
    }

    /// Return all actions granted to `role`.
    pub fn granted_actions(&self, role: &str) -> Vec<ActionDef> {
        let Some(granted) = self.roles.get(role) else {
            return Vec::new();
        };
        self.actions
            .iter()
            .filter(|a| granted.iter().any(|g| g == &a.name))
            .cloned()
            .collect()
    }

    /// Check whether a role exists in the authority.
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.contains_key(role)
    }

    /// Return sorted list of role names.
    pub fn role_names(&self) -> Vec<String> {
        self.roles.keys().cloned().collect()
    }

    /// Check whether a named action is privileged.
    pub fn is_action_privileged(&self, action_name: &str) -> bool {
        self.actions
            .iter()
            .find(|a| a.name == action_name)
            .map(|a| a.privileged)
            .unwrap_or(false)
    }
}
