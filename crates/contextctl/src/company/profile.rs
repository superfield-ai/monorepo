//! The versioned company-domain reference profile (§11.2).
//!
//! A profile is data: every domain names where its authoritative knowledge
//! comes from, how long an observation stays usable, who owns it, where a
//! challenge goes, what a promotion needs, which channels consume it and how
//! much maintenance it may spend. [`CompanyProfile::validate`] names every
//! reason a profile cannot be run. Nothing here reads a store or a clock.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The profile document schema this build reads.
pub const COMPANY_PROFILE_SCHEMA: u32 = 1;

/// A source whose records are authoritative for the domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoritativeImport {
    pub source: String,
    /// The system or role that is the authority for the source.
    pub authority: String,
    /// An import older than this is stale and is not delivered.
    pub refresh_secs: u64,
}

/// A source whose records are observations: usable until the lease lapses,
/// never authoritative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationLease {
    pub source: String,
    pub lease_secs: u64,
}

/// Where a challenge on a topic goes. The topic `*` is the default route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeRoute {
    pub topic: String,
    /// The role that accepts a correction on this topic.
    pub authority_role: String,
    pub deadline_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeLevel {
    Observation,
    Guidance,
    Authoritative,
}

/// What a correction needs before it may be published at `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionRule {
    pub to: KnowledgeLevel,
    /// The role an evaluator must hold. Evaluators are never the proposer.
    pub evaluator_role: String,
    /// Distinct first-hand failure events the correction must rest on.
    pub min_independent_evidence: usize,
    /// Whether the evaluator must be an authenticated human.
    pub requires_human: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsumerChannel {
    pub id: String,
    /// The audience a delivery on this channel is disclosed to.
    pub audience: String,
    /// The oldest authoritative import this channel may be served from.
    pub freshness_secs: u64,
    /// A test channel delivers nothing that counts as use.
    #[serde(default = "yes")]
    pub production: bool,
}

fn yes() -> bool {
    true
}

/// The maintenance a domain may spend per period. A charge past any limit is
/// refused, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceBudget {
    pub period_secs: u64,
    pub max_operations: u64,
    pub model_tokens: u64,
    pub cost_micro_usd: u64,
    pub human_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainConfig {
    pub id: String,
    /// Principal ids that own the domain.
    pub owners: BTreeSet<String>,
    pub imports: Vec<AuthoritativeImport>,
    #[serde(default)]
    pub leases: Vec<ObservationLease>,
    pub challenge_routing: Vec<ChallengeRoute>,
    pub promotions: Vec<PromotionRule>,
    pub channels: Vec<ConsumerChannel>,
    pub budget: MaintenanceBudget,
}

/// Two domains that share records, and the role that resolves conflicts
/// between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlap {
    pub domains: [String; 2],
    pub arbiter_role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanyProfile {
    pub schema_version: u32,
    pub name: String,
    /// The profile's own version. A changed profile is a new version.
    pub version: String,
    pub domains: Vec<DomainConfig>,
    #[serde(default)]
    pub overlaps: Vec<Overlap>,
}

impl CompanyProfile {
    pub fn from_json(text: &str) -> Result<CompanyProfile, String> {
        let p: CompanyProfile = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let issues = p.validate();
        if issues.is_empty() {
            Ok(p)
        } else {
            Err(format!("profile refused:\n{}", issues.join("\n")))
        }
    }

    pub fn domain(&self, id: &str) -> Option<&DomainConfig> {
        self.domains.iter().find(|d| d.id == id)
    }

    /// The declared overlap between two distinct domains.
    pub fn overlap(&self, a: &str, b: &str) -> Option<&Overlap> {
        self.overlaps.iter().find(|o| {
            (o.domains[0] == a && o.domains[1] == b) || (o.domains[0] == b && o.domains[1] == a)
        })
    }

    /// Every reason this profile cannot be run.
    pub fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.schema_version != COMPANY_PROFILE_SCHEMA {
            out.push(format!(
                "unsupported schema_version {}: this build reads {COMPANY_PROFILE_SCHEMA}",
                self.schema_version
            ));
        }
        if self.version.is_empty() {
            out.push("the profile has no version".into());
        }
        if self.domains.is_empty() {
            out.push("the profile declares no domain".into());
        }
        let mut ids = BTreeSet::new();
        for d in &self.domains {
            if !ids.insert(d.id.as_str()) {
                out.push(format!("domain {:?} is declared twice", d.id));
            }
            out.extend(d.validate().into_iter().map(|i| format!("{}: {i}", d.id)));
        }
        for o in &self.overlaps {
            if o.domains[0] == o.domains[1] {
                out.push(format!("overlap of {:?} with itself", o.domains[0]));
            }
            for d in &o.domains {
                if !ids.contains(d.as_str()) {
                    out.push(format!("overlap names undeclared domain {d:?}"));
                }
            }
            if o.arbiter_role.is_empty() {
                out.push(format!("overlap {:?} has no arbiter role", o.domains));
            }
        }
        out
    }
}

impl DomainConfig {
    fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.owners.is_empty() {
            out.push("no owner".into());
        }
        if self.imports.is_empty() {
            out.push("no authoritative import".into());
        }
        for i in &self.imports {
            if i.authority.is_empty() || i.refresh_secs == 0 {
                out.push(format!(
                    "import {:?} needs an authority and a refresh interval",
                    i.source
                ));
            }
            if self.leases.iter().any(|l| l.source == i.source) {
                out.push(format!(
                    "source {:?} is both authoritative and observed",
                    i.source
                ));
            }
        }
        for l in &self.leases {
            if l.lease_secs == 0 {
                out.push(format!("lease for {:?} is zero", l.source));
            }
        }
        if !self.challenge_routing.iter().any(|r| r.topic == "*") {
            out.push("challenge routing has no default `*` route".into());
        }
        for r in &self.challenge_routing {
            if r.authority_role.is_empty() || r.deadline_secs == 0 {
                out.push(format!(
                    "route {:?} needs an authority role and a deadline",
                    r.topic
                ));
            }
        }
        for p in &self.promotions {
            if p.to == KnowledgeLevel::Authoritative && !p.requires_human {
                out.push("promotion to authoritative without a human evaluator".into());
            }
            if p.min_independent_evidence == 0 {
                out.push(format!("promotion to {:?} rests on no evidence", p.to));
            }
        }
        if !self
            .promotions
            .iter()
            .any(|p| p.to == KnowledgeLevel::Guidance)
        {
            out.push("no promotion rule for guidance corrections".into());
        }
        let mut channels = BTreeSet::new();
        for c in &self.channels {
            if !channels.insert(c.id.as_str()) {
                out.push(format!("channel {:?} is declared twice", c.id));
            }
            if c.audience.is_empty() || c.freshness_secs == 0 {
                out.push(format!(
                    "channel {:?} needs an audience and a freshness window",
                    c.id
                ));
            }
        }
        if self.channels.is_empty() {
            out.push("no consumer channel".into());
        }
        let b = &self.budget;
        if b.period_secs == 0 || b.max_operations == 0 {
            out.push("maintenance budget needs a period and an operation limit".into());
        }
        out
    }

    pub fn import(&self, source: &str) -> Option<&AuthoritativeImport> {
        self.imports.iter().find(|i| i.source == source)
    }

    pub fn lease(&self, source: &str) -> Option<&ObservationLease> {
        self.leases.iter().find(|l| l.source == source)
    }

    pub fn channel(&self, id: &str) -> Option<&ConsumerChannel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// The route for `topic`, falling back to the default.
    pub fn route(&self, topic: &str) -> &ChallengeRoute {
        self.challenge_routing
            .iter()
            .find(|r| r.topic == topic)
            .or_else(|| self.challenge_routing.iter().find(|r| r.topic == "*"))
            .expect("a validated domain has a default route")
    }

    pub fn promotion(&self, to: KnowledgeLevel) -> Option<&PromotionRule> {
        self.promotions.iter().find(|p| p.to == to)
    }
}
