//! OCI container launcher: namespaces, cgroups, overlay. Replaces Docker.
//!
//! Scaffold, except `testpg`: an ephemeral Postgres for tests. Its interim backend is the
//! `docker` CLI. The native launcher replaces it in M9 without changing the `testpg` API.

pub mod testmail;
pub mod testpg;
