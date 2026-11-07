//! A real CCSD for melt-cli's tests (feature `melt-deploy-db-password-via-lease`).
//!
//! The harness is the shared test helper `melt_test::ccsd` (feature `ccsd-broker`), the one a consumer app
//! dev-depends on: core is a real `ccsd_core::runtime::Runtime` behind the real daemon socket, in the test process, so
//! `melt init-host` stores its passwords over the same wire messages it sends to a shipped `ccsd`. A workload's
//! endpoint is the real Postgres broker asking that core over its socket for every connection, on a runtime of its own,
//! never on the daemon's. The test process is administrator, broker and workload principal: one UID.
//!
//! Included by `#[path]` from `src/init_host.rs`'s tests, from `tests/deploy_db_broker.rs` and its siblings, and from
//! Platform's `tests/common/deployed.rs`, so not every item is used by each.
#![allow(unused_imports)]

pub use melt_test::ccsd::{
    files_holding, me, now, AdminBrokers, Dir, KeepAlive, TestCcsd, ADMIN_BROKER_SOCKET, PROVIDER,
    SCOPE, STORE_ID,
};
