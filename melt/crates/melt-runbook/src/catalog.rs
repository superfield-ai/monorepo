//! The fixed step catalog every upgrade runbook contains (design: docs/design/runbooks.md).
//! A runbook may add steps. It may never remove one, change its environment, or change its kind.

use crate::model::{Env, Kind};

/// Catalog steps with special execution rules in the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlStep {
    AuthorizeCutover,
    ExecuteMigrate,
    VerifyPostflight,
    RollbackEager,
}

impl ControlStep {
    pub const fn id(self) -> &'static str {
        match self {
            Self::AuthorizeCutover => "prod:authorize-cutover",
            Self::ExecuteMigrate => "prod:execute-migrate",
            Self::VerifyPostflight => "prod:verify-postflight",
            Self::RollbackEager => "prod:rollback-eager",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "prod:authorize-cutover" => Some(Self::AuthorizeCutover),
            "prod:execute-migrate" => Some(Self::ExecuteMigrate),
            "prod:verify-postflight" => Some(Self::VerifyPostflight),
            "prod:rollback-eager" => Some(Self::RollbackEager),
            _ => None,
        }
    }
}

pub struct CatalogStep {
    pub id: &'static str,
    pub env: Env,
    pub kind: Kind,
    /// Runs on the production role. These steps change production or decide to.
    pub cutover: bool,
    /// Steps that must come before this one, directly or through others.
    pub after: &'static [&'static str],
    /// Carries `if: failure()`: it runs only when the step before it failed.
    pub on_failure: bool,
    /// The longest a receipt for this step may live, in hours, where the design fixes one (2 for a baseline or a
    /// live preflight, 48 for a proof or a rehearsal). A runbook may choose a shorter life, never a longer one.
    pub max_receipt_hours: Option<u32>,
}

const fn s(id: &'static str, env: Env, kind: Kind, after: &'static [&'static str]) -> CatalogStep {
    CatalogStep {
        id,
        env,
        kind,
        cutover: false,
        after,
        on_failure: false,
        max_receipt_hours: None,
    }
}

/// A receipt step whose lifetime the design caps.
const fn r(id: &'static str, env: Env, after: &'static [&'static str], hours: u32) -> CatalogStep {
    CatalogStep {
        max_receipt_hours: Some(hours),
        ..s(id, env, Kind::Receipt, after)
    }
}

pub const CATALOG: &[CatalogStep] = &[
    s("ci:code-readiness", Env::Ci, Kind::Check, &[]),
    s(
        "ci:image-provenance",
        Env::Ci,
        Kind::Check,
        &["ci:code-readiness"],
    ),
    s(
        "ci:migration-review",
        Env::Ci,
        Kind::Check,
        &["ci:code-readiness"],
    ),
    s(
        "ci:compat-fixtures",
        Env::Ci,
        Kind::Receipt,
        &["ci:migration-review"],
    ),
    s(
        "ci:rehearse",
        Env::Ci,
        Kind::Receipt,
        &["ci:compat-fixtures", "ci:image-provenance"],
    ),
    r("stage:baseline", Env::Stage, &[], 2),
    r(
        "stage:backup-restore-proof",
        Env::Stage,
        &["stage:baseline"],
        48,
    ),
    r(
        "stage:preflight-live",
        Env::Stage,
        &["stage:backup-restore-proof"],
        2,
    ),
    r(
        "stage:rehearse-twin",
        Env::Stage,
        &["stage:backup-restore-proof"],
        48,
    ),
    r(
        "stage:rehearse-rollback",
        Env::Stage,
        &["stage:rehearse-twin"],
        48,
    ),
    s(
        "stage:report",
        Env::Stage,
        Kind::Gate,
        &["stage:preflight-live", "stage:rehearse-rollback"],
    ),
    r("prod:baseline", Env::Prod, &[], 2),
    s(
        "prod:backup-snapshot",
        Env::Prod,
        Kind::Check,
        &["prod:baseline"],
    ),
    r(
        "prod:preflight-live",
        Env::Prod,
        &["prod:backup-snapshot"],
        2,
    ),
    CatalogStep {
        cutover: true,
        ..s(
            "prod:authorize-cutover",
            Env::Prod,
            Kind::Gate,
            &["prod:preflight-live"],
        )
    },
    CatalogStep {
        cutover: true,
        ..s(
            "prod:execute-migrate",
            Env::Prod,
            Kind::Run,
            &["prod:authorize-cutover"],
        )
    },
    CatalogStep {
        cutover: true,
        ..s(
            "prod:execute-rollout",
            Env::Prod,
            Kind::Run,
            &["prod:execute-migrate"],
        )
    },
    s(
        "prod:verify-postflight",
        Env::Prod,
        Kind::Check,
        &["prod:execute-rollout"],
    ),
    CatalogStep {
        cutover: true,
        on_failure: true,
        ..s(
            "prod:rollback-eager",
            Env::Prod,
            Kind::Run,
            &["prod:verify-postflight"],
        )
    },
    s(
        "prod:report",
        Env::Prod,
        Kind::Gate,
        &["prod:verify-postflight"],
    ),
];

pub fn find(id: &str) -> Option<&'static CatalogStep> {
    CATALOG.iter().find(|c| c.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_carry_their_environment() {
        let mut seen = HashSet::new();
        for c in CATALOG {
            assert!(seen.insert(c.id), "duplicate {}", c.id);
            assert_eq!(
                c.id.split(':').next(),
                Some(c.env.name()),
                "{} must start with its environment",
                c.id
            );
        }
    }

    #[test]
    fn every_after_reference_exists_in_the_same_environment() {
        for c in CATALOG {
            for a in c.after {
                let dep = find(a).unwrap_or_else(|| panic!("{} names missing {a}", c.id));
                assert_eq!(
                    dep.env, c.env,
                    "{} depends on {a} across environments. The environment rule handles that",
                    c.id
                );
            }
        }
    }

    #[test]
    fn receipt_lifetimes_are_two_or_forty_eight_hours_where_the_design_fixes_them() {
        let capped: Vec<(&str, u32)> = CATALOG
            .iter()
            .filter_map(|c| c.max_receipt_hours.map(|h| (c.id, h)))
            .collect();
        assert_eq!(capped.len(), 7);
        for (id, hours) in capped {
            assert!(matches!(hours, 2 | 48), "{id}: {hours}");
            assert_eq!(find(id).unwrap().kind, Kind::Receipt, "{id}");
        }
    }

    #[test]
    fn the_catalog_is_acyclic() {
        fn visit(id: &str, stack: &mut Vec<String>) {
            assert!(!stack.contains(&id.to_string()), "cycle through {id}");
            stack.push(id.to_string());
            for a in find(id).unwrap().after {
                visit(a, stack);
            }
            stack.pop();
        }
        for c in CATALOG {
            visit(c.id, &mut Vec::new());
        }
    }

    #[test]
    fn only_production_steps_use_the_cutover_role_and_only_one_is_a_failure_step() {
        assert!(CATALOG
            .iter()
            .filter(|c| c.cutover)
            .all(|c| c.env == Env::Prod));
        assert_eq!(CATALOG.iter().filter(|c| c.on_failure).count(), 1);
        assert_eq!(
            CATALOG.iter().filter(|c| c.kind == Kind::Gate).count(),
            3,
            "stage report, authorize, prod report"
        );
    }
}
