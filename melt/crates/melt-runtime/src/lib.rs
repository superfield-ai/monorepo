//! OCI container launcher: namespaces, cgroups, overlay. Replaces Docker.
//!
//! Design: `docs/design/runtime.md`. A service is an OCI image named by digest. [`ImageStore`] fills a local OCI
//! image layout from a layout directory or a distribution registry, verifying every blob. [`Runtime`] launches an
//! image with Linux namespaces, cgroup v2 limits, and an overlay root, checks its health, replaces it with a new
//! digest, and rolls back to the previous one. There is no daemon and no other runtime binary.
//!
//! Direction since the owner decision of 23 October 2026 (`melt/docs/decisions.md`): `melt-runtime` starts
//! containers through a fastenv provider. The owner decision of 1 November 2026 amends it: Melt keeps both launchers. This
//! launcher stays the default, and [`LocalProvider`] wraps a [`Runtime`] behind `fastenv::backend::Backend`
//! (`stop`, `snapshot`, and a bounded `logs` only). The native fastenv provider is opt-in and experimental. Its
//! Melt-side client, [`native`], and the scheduler's `NativeLauncher` ([`scheduler_launcher`]) are implemented
//! (`docs/design/deploy.md`, "Native deployment client, as implemented"). The Docker backend lives in fastenv,
//! off by default. `docs/design/runtime.md` ("Provider contract") has the rest. `melt-runtime` keeps deploys, health checks, rollback, and
//! service records.
//!
//! `testpg` and `testmail` are test helpers that start Postgres and Greenmail through this launcher, with a
//! published loopback port and a named user. No Docker CLI is involved (`docs/decisions.md`, 2026-10-12).
//! `testchild` runs one test again in a child process with its own environment, so no test changes its own.
//! `testreap` ties the processes a test starts, which are not its children, to the test process's life.
//! `testimages` lists every image the tests pin, for the store a run with no egress takes them from.

mod cgroup;
mod error;
mod health;
mod image_user;
mod landlock;
mod launch;
mod net;
mod plain;
mod provider;
mod reference;
mod registry;
mod retarget;
mod rootless;
mod seccomp;
mod service;
mod state;
mod store;
mod sys;
mod telemetry;
mod testrt;
mod translate;
mod unpack;
mod unpriv;
mod usage;
mod users;

// Hero Pass synthesis proposals (see docs/prototypes/hero-pass/coverage.md). Inert, review-only
// types: none is registered with Runtime, LocalProvider or melt deploy.
pub mod compose_plan;
pub mod credential_orchestration;
pub mod credential_start;
pub mod event_sources;
pub mod fastenv_token;
// Hero Pass scaffold of the forge plan (docs/prototypes/forge-hero-pass/README.md). Inert and review-only.
pub mod forge_jobs;
pub mod launcher_retirement;
pub mod native;
pub mod native_app;
pub mod native_default_gate;
pub mod native_job;
pub mod native_job_fixture;
pub mod provider_migration;
pub mod runtime_review;
pub mod scheduler;
pub mod scheduler_controller;
pub mod scheduler_launcher;

pub mod testchild;
pub mod testimages;
pub mod testmail;
pub mod testpg;
pub mod testreap;
pub mod testregistry;

pub use error::Error;
/// The skip log of a test that returns early (`self-skipping-tests-declared-everywhere`): it prints
/// `not run: <test>: <reason>` and appends the test to `FORGE_TEST_SKIP_LOG`, so the CI report lists the
/// test as not run. Platform links FastEnv only through this crate, so its tests reach the function here.
pub use fastenv::conformance::record_skip;
pub use health::{Health, HealthCheck, Probe};
pub use image_user::{image_passwd, passwd_user, ImageSource};
pub use launch::{Container, Exit, Limits, Mount, Network, Published, MAX_MOUNTS};
pub use provider::LocalProvider;
pub use reference::{Digest, ImageRef, RefError};
pub use registry::{Registry, Trust};
pub use rootless::Mode;
pub use service::{Deployed, GcReport, Runtime, RuntimeConfig, ServiceSpec, ServiceStatus};
pub use store::{ImageStore, ImportCaps, ResolvedImage};
pub use telemetry::{SpanSink, TelemetryConfig, DEFAULT_SAMPLE_INTERVAL};
pub use unpriv::{as_account, Tier, TIER_CAP};
