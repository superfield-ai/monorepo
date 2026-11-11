//! Action execution and authority gate enforcement.
//!
//! Enforces that mutating operations and capability invocations cannot bypass
//! server authority (`chord/frames.md` §5.3, §6). An unprivileged action on a
//! surface fails with the exact normative Chord denial reason string:
//! `role '<role>' lacks capability '<cap>'`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authority::Authority;

/// Result of a successfully executed action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    pub action: String,
    pub capability: String,
    pub privileged: bool,
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

/// Errors occurring during action invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ActionError {
    /// Authority denied the action invocation.
    Denied {
        role: String,
        capability: String,
        reason: String,
    },
    /// The invoked action is not declared in the baseline domain spec.
    UnknownAction { action: String, reason: String },
    /// The claimed role is not declared in the baseline domain spec.
    UnknownRole { role: String, reason: String },
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionError::Denied { reason, .. } => write!(f, "action denied: {reason}"),
            ActionError::UnknownAction { reason, .. } => write!(f, "unknown action: {reason}"),
            ActionError::UnknownRole { reason, .. } => write!(f, "unknown role: {reason}"),
        }
    }
}

impl std::error::Error for ActionError {}

/// Execute an action on a surface under a role's authority.
///
/// Fails with `ActionError::Denied` if the role lacks the action or its required capability.
pub fn execute_action(
    authority: &Authority,
    role: &str,
    action_name: &str,
    payload: Option<&Value>,
) -> Result<ActionResult, ActionError> {
    if !authority.has_role(role) {
        return Err(ActionError::UnknownRole {
            role: role.to_string(),
            reason: format!("unknown role '{role}'"),
        });
    }

    let action_def = authority
        .actions
        .iter()
        .find(|a| a.name == action_name)
        .ok_or_else(|| ActionError::UnknownAction {
            action: action_name.to_string(),
            reason: format!("unknown action '{action_name}'"),
        })?;

    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: dead since the named-grant fix: a role granted the named action
    // always passes `is_allowed` for that action's capability, so the named-grant check below decides alone. Delete this
    // block. Keep the normative Chord reason `role '<role>' lacks capability '<cap>'` (chord/frames.md, asserted by
    // the tests in lib.rs and tests/role_scoped_surface.rs) for the denial, or change those tests and the frame spec.
    // Check authority against required capability
    if !authority.is_allowed(role, &action_def.capability) {
        let reason = format!(
            "role '{}' lacks capability '{}'",
            role, action_def.capability
        );
        return Err(ActionError::Denied {
            role: role.to_string(),
            capability: action_def.capability.clone(),
            reason,
        });
    }

    // The named action must be granted to the role, not merely a sibling with the same capability.
    if !authority.is_action_granted(role, action_name) {
        return Err(ActionError::Denied {
            role: role.to_string(),
            capability: action_def.capability.clone(),
            reason: format!("role '{role}' is not granted action '{action_name}'"),
        });
    }

    Ok(ActionResult {
        action: action_name.to_string(),
        capability: action_def.capability.clone(),
        privileged: action_def.privileged,
        applied: true,
        payload: payload.cloned(),
    })
}
