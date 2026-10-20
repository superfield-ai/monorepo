//! Service, config, and lifecycle types shared by every melt crate.
//!
//! Standard library only. Blueprint domains: ARCH.

pub mod actor;
pub mod config;
pub mod error;
pub mod mount;
pub mod redact;
pub mod service;

pub use actor::{ActorKind, ActorType, AuditEntry, AuditResult, Capability};
pub use config::{Config, ConfigError};
pub use error::{Error, Result};
pub use redact::Redacted;
pub use service::{Lifecycle, Service, State};
