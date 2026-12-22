//! ccsd-core: sealed secret store, envelope AEAD, KEK management, audit signing,
//! and multisig verification.
//!
//! This is the privileged process. It owns the unsealed key material and has
//! no network listener and no generic JSON parser. The one JSON a peer's
//! request carries is the release manifest of typed signing format 2
//! ([`release_manifest`], ADR 0040): bounded, one fixed shape, unknown fields
//! refused. The policy authoring file is the operator's own input, read by the
//! `ccsd-ctl` program in the operator's process and never in the daemon. The
//! code of each shipped program is in [`programs`].
//!
//! Implemented so far: the local Unix socket daemon in [`daemon`], the
//! in-memory key operations in [`keys`], and the runtime policy, journal,
//! denial latch and signed audit subset in [`policy`], [`journal`], [`latch`],
//! [`audit`] and [`runtime`], and the software-sealed development vault in
//! [`seal`] and [`vault`], and the provider mint and revoke contract in
//! [`provider`] (proven against a local fake provider only), and the
//! per-request proxy authorization and static-key broker path in
//! [`runtime`] and [`broker`] (proven against in-process fixtures only), and
//! the TLS-terminating proxy transport in [`proxy`]. Since 27 October 2026
//! (Hero Pass, a non-deployable prototype) the daemon also dispatches the
//! `ccsd-protocol` control messages (types 32 to 57) to a [`runtime::Runtime`]
//! when one is attached with [`daemon::Daemon::with_runtime`]; the `ccsd`
//! binary attaches one when started with `--store`, and answers them
//! `Unavailable` without it. Since 29 October 2026
//! it also holds the leak monitor of ADR 0006: the source contract and the
//! privileged raw-spool adapter in [`log_source`], the worker loop in
//! [`monitor`], and the durable incident store, cursor and reports on the
//! runtime. Since 15 November 2026 the `ccsd` binary starts that monitor as a
//! process (`--monitor`, `ccsd-monitor`, [`monitor_supervisor`]) under the
//! monitor UID, and it talks to core only over the socket (message types 92 to
//! 97, served by [`monitor_wire`]). Hardened sealing, Tier 2 custody,
//! approval, and any real provider adapter are not implemented. Since 30
//! October 2026 [`binding`] holds the lifecycle watcher, the activation
//! receipt and the liveness reconciliation (`ccsd-bind-session-to-container`),
//! against a source trait only: no fastenv wire client exists. The execution-proxy event source of ADR 0006 is in [`proxy_source`], against an in-test writer only: the real proxy emits no events yet.

pub mod accept;
pub mod approval;
pub mod artifacts;
pub mod audit;
pub mod binding;
pub mod bound_timing;
pub mod broker;
pub mod broker_identity;
pub mod broker_supervisor;
pub mod capture_source;
pub mod checkpoint;
pub mod codec;
pub mod daemon;
pub mod fastenv_source;
pub mod fastenv_token;
pub mod fastenv_watch;
pub mod fence_client;
pub mod fence_wire;
pub mod fencing;
pub mod fencing_config;
pub mod fencing_wire;
pub mod file_source;
pub mod http_adapter;
pub mod identity_gateway;
pub mod install;
pub mod install_cli;
pub mod journal;
#[cfg(feature = "test-journal-group-hooks")]
mod journal_hooks;
pub mod keys;
pub mod latch;
pub mod log_source;
pub mod mcp;
pub mod monitor;
pub mod monitor_core;
pub mod monitor_supervisor;
pub mod monitor_wire;
pub mod operator_import;
pub mod operator_seal;
pub mod pg_broker;
pub mod pg_issue;
pub mod pg_rotation;
pub mod pkcs11_approver;
pub mod pkcs11_seal;
pub mod platform;
pub mod policy;
pub mod programs;
pub mod provider;
pub mod provider_aws_sts;
pub mod provider_broker;
pub mod provider_client;
pub mod provider_forgejo;
pub mod provider_github;
pub mod provider_wire;
pub mod proxy;
pub mod proxy_emit;
pub mod proxy_events;
pub mod proxy_receiver;
pub mod proxy_source;
pub mod proxy_workload;
pub mod receipt;
pub mod release_manifest;
pub mod restore_cli;
pub mod rotation_client;
#[cfg(feature = "test-fixture-rotation-adapter")]
pub mod rotation_fixture;
pub mod rotation_timer;
pub mod rotation_wire;
pub mod runtime;
pub mod seal;
pub mod seal_client;
pub mod seal_qualification;
pub mod seal_wire;
pub mod secret_sync_client;
pub mod session_keep;
pub mod shipper;
pub mod signing_key_client;
pub mod signing_keys;
pub mod ssh_cert;
pub mod ssh_issue;
pub mod ssh_session;
pub mod store_format;
pub mod team_client;
pub mod team_wire;
pub mod typed_sign;
pub mod vault;
pub mod watcher;
