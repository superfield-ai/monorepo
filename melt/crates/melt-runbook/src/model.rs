//! The runbook file format. A runbook is a workctl flow that uses a small subset of its fields
//! (design: docs/design/runbooks.md). Unknown fields are a parse error, which keeps every runbook valid workctl input.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub name: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    #[serde(default)]
    pub run: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(default, rename = "runs-on")]
    pub runs_on: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_minutes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, rename = "if", skip_serializing_if = "Option::is_none")]
    pub if_condition: Option<String>,
}

impl Step {
    /// Whether this step runs its command on the target host over ssh (`MELT_TARGET: host`). Otherwise it runs on the
    /// runner node that executes the runbook. The runbook process itself never runs on the host (owner decision,
    /// 5 November 2026). The host and the ssh identity come from the node's configuration, never from the runbook.
    pub fn on_host(&self) -> bool {
        self.env.get("MELT_TARGET").map(String::as_str) == Some("host")
    }
}

/// The four environments, in promotion order. `dev` is one developer or dev host, before ci.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Env {
    Dev,
    Ci,
    Stage,
    Prod,
}

impl Env {
    pub fn name(self) -> &'static str {
        match self {
            Env::Dev => "dev",
            Env::Ci => "ci",
            Env::Stage => "stage",
            Env::Prod => "prod",
        }
    }

    pub fn parse(s: &str) -> Option<Env> {
        match s {
            "dev" => Some(Env::Dev),
            "ci" => Some(Env::Ci),
            "stage" => Some(Env::Stage),
            "prod" => Some(Env::Prod),
            _ => None,
        }
    }

    /// The environment that must be finished before this one may start.
    pub fn previous(self) -> Option<Env> {
        match self {
            Env::Dev => None,
            Env::Ci => Some(Env::Dev),
            Env::Stage => Some(Env::Ci),
            Env::Prod => Some(Env::Stage),
        }
    }
}

/// What a step does. Carried in the step's `MELT_STEP_KIND` variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A cheap live probe, run every time.
    Check,
    /// An expensive step whose success is remembered as a receipt.
    Receipt,
    /// A plain action.
    Run,
    /// A human decision, parked until attested.
    Gate,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Check => "check",
            Kind::Receipt => "receipt",
            Kind::Run => "run",
            Kind::Gate => "gate",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "check" => Some(Kind::Check),
            "receipt" => Some(Kind::Receipt),
            "run" => Some(Kind::Run),
            "gate" => Some(Kind::Gate),
            _ => None,
        }
    }
}
