//! The forge: seams for the products of `docs/prototypes/forge-prototype-plan.md` section 4, and the one flow
//! of its section 4.9 wired through them.
//!
//! Hero Pass scaffold (`docs/prototypes/forge-hero-pass/README.md`). It is a compile-only proposal. This
//! library is not the Platform executable: `main.rs` declares its own modules and uses none of these. No route,
//! worker operation, catalog row, table or hook is registered here. Every seam that would touch authority,
//! data, billing, credentials, isolation or a ref has one implementation, [`flow::Unbuilt`], which refuses
//! every call with an [`Unsupported`] that names the owning component and the plan row.
//!
//! Dependency rules kept: Platform links Sharp directly (owner decision 8, [`queue::SharpEngine`]). It links
//! no ctl crate, so the plan store and flowd are named by wire contract only. It reaches FastEnv only through
//! Melt (`melt_runtime::forge_jobs`).
//!
//! | Plan section | Module |
//! |---|---|
//! | 4.1 Git remote and code browser | [`code`] |
//! | 4.2 Workflows | [`workflows`] |
//! | 4.3 CI | [`ci`] |
//! | 4.4 Tickets and the plan | [`tickets`], [`members`] |
//! | 4.5 Merge queue with Sharp | [`queue`] |
//! | 4.6 CI memory | [`ci_memory`] |
//! | 4.7 Rust build cache | [`build_cache`] |
//! | 4.8 Human pages | [`pages`] |
//! | 4.9 The one flow | [`flow`] |
//! | 4.10 API | [`api`] |

use std::fmt;

use uuid::Uuid;

pub mod api;
pub mod build_cache;
pub mod ci;
pub mod ci_memory;
pub mod code;
pub mod flow;
pub mod members;
pub mod pages;
pub mod queue;
pub mod tickets;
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

/// A named refusal: the forge cannot do this yet. It is never a product error an agent caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    /// A stable name, such as `forge_plan_store_unbuilt`.
    pub code: &'static str,
    pub owner: Component,
    /// The row of the forge plan this waits on.
    pub requirement: &'static str,
    /// What the owning component said, when it said something.
    pub detail: Option<String>,
}

impl Unsupported {
    pub const fn new(code: &'static str, owner: Component, requirement: &'static str) -> Self {
        Unsupported {
            code,
            owner,
            requirement,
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
            "{}: unsupported, waits on {} ({})",
            self.code,
            self.owner.as_str(),
            self.requirement
        )?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Unsupported {}

/// One repository on the Superfield remote: `/git/<tenant>/<name>.git`. The tenant comes from the principal,
/// never from a path (`platform/docs/architecture.md`, "Tenants and Git ingress", rule 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub tenant: Uuid,
    pub name: String,
}

/// One project of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectRef {
    pub tenant: Uuid,
    pub project: Uuid,
}
