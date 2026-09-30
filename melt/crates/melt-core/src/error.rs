use crate::config::ConfigError;
use std::fmt;

/// The error type every melt crate converts into at its public boundary.
#[derive(Debug)]
pub enum Error {
    Config(ConfigError),
    /// The caller may not do this. Message is safe to show to the caller.
    Denied(&'static str),
    /// A dependency failed. Carries a code, never a payload, so it is safe to log.
    Unavailable {
        dependency: &'static str,
        code: &'static str,
    },
    Internal(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(e) => write!(f, "config: {e}"),
            Error::Denied(m) => write!(f, "denied: {m}"),
            Error::Unavailable { dependency, code } => {
                write!(f, "{dependency} unavailable: {code}")
            }
            Error::Internal(m) => write!(f, "internal: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<ConfigError> for Error {
    fn from(e: ConfigError) -> Self {
        Error::Config(e)
    }
}
