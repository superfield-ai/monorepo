//! High-level UI service for Chord spec validation, role-scoped surface serving,
//! and authoritative action execution.

use std::fmt;

use serde_json::Value;

use crate::action::{execute_action, ActionError, ActionResult};
use crate::authority::{ActionDef, Authority, AuthorityError};
use crate::pin::PinError;
use crate::surface::{scope_surface, RoleScopedSurface, SurfaceClass, SurfaceError};
use crate::validator::{Observation, Validator, Verdict};

/// Errors occurring during UI service construction or operation.
#[derive(Debug)]
pub enum UiServiceError {
    Pin(PinError),
    InvalidSpec(Observation),
    Authority(AuthorityError),
    Surface(SurfaceError),
    Action(ActionError),
}

impl fmt::Display for UiServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UiServiceError::Pin(err) => write!(f, "contract pin error: {err}"),
            UiServiceError::InvalidSpec(obs) => {
                write!(f, "spec validation rejected: {:?}", obs.diagnostic_kinds)
            }
            UiServiceError::Authority(err) => write!(f, "authority error: {err}"),
            UiServiceError::Surface(err) => write!(f, "surface error: {err}"),
            UiServiceError::Action(err) => write!(f, "action error: {err}"),
        }
    }
}

impl std::error::Error for UiServiceError {}

impl From<PinError> for UiServiceError {
    fn from(err: PinError) -> Self {
        UiServiceError::Pin(err)
    }
}

impl From<AuthorityError> for UiServiceError {
    fn from(err: AuthorityError) -> Self {
        UiServiceError::Authority(err)
    }
}

impl From<SurfaceError> for UiServiceError {
    fn from(err: SurfaceError) -> Self {
        UiServiceError::Surface(err)
    }
}

impl From<ActionError> for UiServiceError {
    fn from(err: ActionError) -> Self {
        UiServiceError::Action(err)
    }
}

/// The stateful UI service that validates specs, serves role-scoped surfaces,
/// and enforces action execution authority.
pub struct UiService {
    validator: Validator,
    baseline_spec: Value,
    authority: Authority,
}

impl UiService {
    /// Create a new UI service from a baseline domain spec using the embedded contract.
    pub fn new(baseline_spec: Value) -> Result<Self, UiServiceError> {
        let validator = Validator::load_embedded()?;
        Self::with_validator(validator, baseline_spec)
    }

    /// Create a new UI service with an explicitly provided validator.
    pub fn with_validator(
        validator: Validator,
        baseline_spec: Value,
    ) -> Result<Self, UiServiceError> {
        let obs = validator.validate(&baseline_spec);
        if obs.verdict != Verdict::Accept {
            return Err(UiServiceError::InvalidSpec(obs));
        }

        let authority = Authority::from_spec(&baseline_spec, &validator.privileged_capabilities)?;

        Ok(UiService {
            validator,
            baseline_spec,
            authority,
        })
    }

    /// Serve the presentation surface scoped to `role` for `surface_class`.
    pub fn serve_surface(
        &self,
        role: &str,
        surface_class: SurfaceClass,
    ) -> Result<RoleScopedSurface, SurfaceError> {
        scope_surface(&self.baseline_spec, &self.authority, role, surface_class)
    }

    /// Execute an action on a surface under `role`'s authority.
    pub fn execute_action(
        &self,
        role: &str,
        action_name: &str,
        payload: Option<&Value>,
    ) -> Result<ActionResult, ActionError> {
        execute_action(&self.authority, role, action_name, payload)
    }

    /// Return all role names declared in the baseline spec.
    pub fn roles(&self) -> Vec<String> {
        self.authority.role_names()
    }

    /// Return actions granted to `role`.
    pub fn actions_for_role(&self, role: &str) -> Vec<ActionDef> {
        self.authority.granted_actions(role)
    }

    /// Return reference to the baseline spec.
    pub fn baseline_spec(&self) -> &Value {
        &self.baseline_spec
    }

    /// Return reference to the frozen authority.
    pub fn authority(&self) -> &Authority {
        &self.authority
    }

    /// Return reference to the validator.
    pub fn validator(&self) -> &Validator {
        &self.validator
    }
}
