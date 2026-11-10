//! Source readers: a committed revision read through `git`, or a working
//! tree hashed into a snapshot digest.
//!
//! [`ContentSource`] is what the assembler needs from a source. The two readers of
//! [`Source`] (a `git` subprocess and the file system) are behind the `harness` feature. A caller
//! without it implements the trait over its own store (`assemble_from`).

use crate::manifest::Provenance;
use crate::policy::PathDenied;
#[cfg(not(feature = "harness"))]
use crate::request::Source;

pub enum ReadOutcome {
    Content(Vec<u8>),
    Missing,
    NotRegularFile,
    Denied(PathDenied),
}

/// Content the assembler reads: what it is (provenance, digest, whether it can change under the
/// reader) and the bytes at a normalized relative path.
pub trait ContentSource {
    fn provenance(&self) -> Provenance;
    /// Digest of the whole source, part of the cache key.
    fn source_digest(&self) -> String;
    /// A mutable source is labelled so: its items carry the working-tree trust class.
    fn mutable(&self) -> bool;
    /// Read a normalized relative path. Symlink or escape denial is the source's to report.
    fn read(&self, normalized: &str) -> Result<ReadOutcome, String>;
}

/// Open a source. Without the `harness` feature there is no reader for either kind.
#[cfg(not(feature = "harness"))]
pub fn open(_source: &Source, _roots: &[String]) -> Result<NoSource, String> {
    Err(
        "a revision or a working tree is read by the `harness` feature; \
         supply the content through `assemble_from`"
            .to_string(),
    )
}

/// The type of a source nobody opened: it cannot be built.
#[cfg(not(feature = "harness"))]
pub enum NoSource {}

#[cfg(not(feature = "harness"))]
impl ContentSource for NoSource {
    fn provenance(&self) -> Provenance {
        match *self {}
    }
    fn source_digest(&self) -> String {
        match *self {}
    }
    fn mutable(&self) -> bool {
        match *self {}
    }
    fn read(&self, _normalized: &str) -> Result<ReadOutcome, String> {
        match *self {}
    }
}

#[cfg(feature = "harness")]
pub use crate::source_harness::open;
