//! One error type for the launcher. Each variant says what failed in words an operator can act on.

use std::fmt;
use std::io;

use crate::reference::{Digest, RefError};

#[derive(Debug)]
pub enum Error {
    /// The reference could not be used, for example a tag with no digest.
    Ref(RefError),
    /// A blob's bytes do not hash to the digest that names them.
    DigestMismatch {
        expected: Digest,
        actual: Digest,
    },
    /// A blob's length differs from its descriptor.
    SizeMismatch {
        digest: Digest,
        expected: u64,
        actual: u64,
    },
    /// The image, or one of its blobs, is not in the store or the source.
    NotFound(String),
    /// The image is valid OCI but uses something this runtime does not support.
    Unsupported(String),
    /// A manifest, index, or configuration is not valid.
    Invalid(String),
    /// The registry answered with an error.
    Registry(String),
    /// The host cannot run containers: not root, no cgroup v2, a missing controller, or a bad runtime root.
    Host(String),
    /// A step of the container launch failed with an errno.
    Launch {
        step: &'static str,
        errno: i32,
    },
    /// A step of the container launch refused what the image asked for, for example a user it does not define.
    Refused {
        step: &'static str,
        reason: String,
    },
    /// The new container did not become healthy in time.
    Unhealthy(String),
    /// No such service, or no previous digest to roll back to.
    Service(String),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Ref(e) => write!(f, "{e}"),
            Error::DigestMismatch { expected, actual } => write!(
                f,
                "blob refused: its content hashes to {actual}, but it is named {expected}"
            ),
            Error::SizeMismatch {
                digest,
                expected,
                actual,
            } => write!(
                f,
                "blob {digest} refused: {actual} bytes, but its descriptor says {expected}"
            ),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::Invalid(m) => write!(f, "invalid image: {m}"),
            Error::Registry(m) => write!(f, "registry: {m}"),
            Error::Host(m) => write!(f, "this host cannot run containers: {m}"),
            Error::Launch { step, errno } => write!(
                f,
                "container launch failed at {step}: {}",
                io::Error::from_raw_os_error(*errno)
            ),
            Error::Refused { step, reason } => {
                write!(f, "container launch refused at {step}: {reason}")
            }
            Error::Unhealthy(m) => write!(f, "unhealthy: {m}"),
            Error::Service(m) => write!(f, "service: {m}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<RefError> for Error {
    fn from(e: RefError) -> Self {
        Error::Ref(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
