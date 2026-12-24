//! The forge: seams for the products of `docs/prototypes/forge-prototype-plan.md` section 4, and the one flow of
//! its section 4.9 wired through them.
//!
//! It compiles and it has never run. The Platform executable reaches this one copy through the library crate, never
//! as a module of its own: the API's side is `src/forge_routes.rs` and the Git worker's side is
//! `src/forge_worker.rs`. Both do nothing unless `PLATFORM_FORGE_CONFIG` names a configuration ([`config`]). No
//! table belongs to the forge. The `pre-receive` hook (`src/refs.rs`) asks [`code::trunk_rule`] for a repository the
//! configuration names.
//!
//! The executable is another crate, so a private constructor here is one the executable cannot call. That is why
//! [`members::ReaderGrant`] and [`ci::ProtectedGreen`] live here, and the receipt verifier with them
//! (`crate::ci_receipt`).
//!
//! Two kinds of code live here, and each block's `Status` says which it is.
//!
//! - **Reads and computations**, implemented and untested: branches and commits from a bare repository, write
//!   sets and overlaps, a text forecast of a candidate, workflow digests, template checks, liveness sets, and
//!   pages drawn as text from rows a caller supplies.
//! - **Named refusals.** A seam with a missing piece refuses with an [`Unsupported`] that names the owning component
//!   and the feature it waits on. A landing takes a proof that only a verified protected receipt makes, and a reuse
//!   takes a proof type with no value.
//!
//! Each block names its feature of the plan document's section 6. Those ids are not filed in the plan store.
//!
//! Dependency rules kept: Platform links Sharp directly (owner decision 8, [`queue::SharpEngine`]). It links no
//! ctl crate, so the plan store and flowd are named by wire contract only ([`plan_client`]). It reaches FastEnv
//! only through Melt (`melt_runtime::forge_jobs`).
//!
//! | Feature | Module |
//! |---|---|
//! | `platform-forge-branch-and-commit-lists`, `platform-forge-trunk-rule` | [`code`] |
//! | `platform-forge-workflow-registry` | [`workflows`] |
//! | `platform-forge-ci-lists` | [`ci`] |
//! | `platform-forge-tickets` | [`tickets`], [`plan_client`] |
//! | `platform-forge-queue-actor-and-billing`, `platform-forge-project-reader-role` | [`members`] |
//! | `platform-forge-serial-queue`, `platform-forge-questions` | [`queue`], [`plan_client`] |
//! | `platform-forge-ci-memory` | [`ci_memory`] |
//! | `platform-forge-build-store` | [`build_cache`], [`build_store`], [`trunk_build`] |
//! | `platform-forge-pages` | [`pages`] |
//! | `platform-forge-agent-pages` (owner decision 22) | [`views`] |
//! | the runtime setting of all of them | [`config`] |
//!
//! [`api`] lists the operations of plan section 4.10, and [`flow`] joins the seams.

use std::fmt;
use std::path::PathBuf;

use uuid::Uuid;

pub mod api;
pub mod build_cache;
pub mod build_store;
pub mod ci;
pub mod ci_memory;
pub mod code;
pub mod config;
pub mod flow;
pub mod members;
pub mod pages;
pub mod plan_client;
pub mod project_plans;
pub mod queue;
pub mod tickets;
pub mod trunk_build;
pub mod views;
pub mod workflows;

/// The component that owes the missing piece (plan section 5, owner decision 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Platform,
    Sharp,
    Ctl,
    FastEnv,
    Melt,
}

impl Component {
    pub fn as_str(self) -> &'static str {
        match self {
            Component::Platform => "platform",
            Component::Sharp => "sharp",
            Component::Ctl => "ctl",
            Component::FastEnv => "fastenv",
            Component::Melt => "melt",
        }
    }
}

/// A named refusal: the forge cannot do this yet. It is never an error an agent caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    /// A stable name, such as `forge_plan_store_unbuilt`.
    pub code: &'static str,
    pub owner: Component,
    /// The feature of the forge plan this waits on, or the owner decision that forbids it.
    pub waits_on: &'static str,
    /// What the owning component said, when it said something.
    pub detail: Option<String>,
}

impl Unsupported {
    pub const fn new(code: &'static str, owner: Component, waits_on: &'static str) -> Self {
        Unsupported {
            code,
            owner,
            waits_on,
            detail: None,
        }
    }

    pub fn because(mut self, detail: impl fmt::Display) -> Self {
        self.detail = Some(detail.to_string());
        self
    }
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: unsupported in {}, waits on {}",
            self.code,
            self.owner.as_str(),
            self.waits_on
        )?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

/// Why a seam gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeError {
    /// The forge cannot do this yet.
    Unsupported(Unsupported),
    /// The code is there and this call failed: a bad name, a missing branch, an unreadable repository. `code` is
    /// stable, and `detail` is for a reader.
    Failed { code: &'static str, detail: String },
    /// The plan service answered and refused. It changed nothing. `status` and `code` are its own.
    Refused {
        status: u16,
        code: String,
        detail: String,
        /// Whether the same call, sent again unchanged, may succeed.
        retryable: bool,
    },
}

impl ForgeError {
    pub fn failed(code: &'static str, detail: impl fmt::Display) -> ForgeError {
        ForgeError::Failed {
            code,
            detail: detail.to_string(),
        }
    }
}

impl From<Unsupported> for ForgeError {
    fn from(u: Unsupported) -> Self {
        ForgeError::Unsupported(u)
    }
}

impl fmt::Display for ForgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForgeError::Unsupported(u) => u.fmt(f),
            ForgeError::Failed { code, detail } => write!(f, "{code}: {detail}"),
            ForgeError::Refused { code, detail, .. } => write!(f, "{code}: {detail}"),
        }
    }
}

impl std::error::Error for ForgeError {}

/// One repository on the Superfield remote: `/git/<tenant>/<name>.git`. The tenant comes from the principal,
/// never from a path (`platform/docs/architecture.md`, "Tenants and Git ingress", rule 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub tenant: Uuid,
    pub name: String,
}

/// The worker's directory of bare repositories: `<data_dir>/repos`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReposRoot(pub PathBuf);

impl ReposRoot {
    /// The bare repository of `repo`. The name must be one plain path component, by the executable's own rule
    /// (`wire.rs`, `valid_repo_name`), which this library cannot link.
    pub fn dir(&self, repo: &RepoRef) -> Result<PathBuf, ForgeError> {
        let name = &repo.name;
        let plain = !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('.')
            && !name.ends_with(".git")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !plain {
            return Err(ForgeError::failed(
                "forge_invalid_repository",
                format!("{name:?}"),
            ));
        }
        Ok(self
            .0
            .join(repo.tenant.to_string())
            .join(format!("{name}.git")))
    }
}

/// One project of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectRef {
    pub tenant: Uuid,
    pub project: Uuid,
}
