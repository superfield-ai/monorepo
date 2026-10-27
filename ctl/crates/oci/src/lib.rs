//! The node OCI registry (`ci-node-oci-registry`,
//! `docs/technical/ci-node-oci-registry.md`): a content-addressed store of
//! digest-pinned images, the access rules that decide which repository may
//! serve which digest, and a pull-only, digest-only HTTP server over both.
//!
//! The store is the OCI image-layout shape, `<root>/blobs/sha256/<hex>`, and
//! holds manifests and blobs alike. Nothing in this crate writes to it except
//! [`store::Store::put_verified`], which refuses content that does not match
//! its digest, so a file's name is its promise.

pub mod access;
pub mod descriptor;
pub mod digest;
pub mod fill;
pub mod manifest;
pub mod serve;
pub mod store;

pub use access::{Access, Kind, Pin};
pub use descriptor::{Descriptor, Grant, Refusal};
pub use digest::Digest;
pub use store::Store;
