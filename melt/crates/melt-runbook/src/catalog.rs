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
}

const fn s(id: &'static str, env: Env, kind: Kind, after: &'static [&'static str]) -> CatalogStep {
    CatalogStep {
        id,
        env,
        kind,
        cutover: false,
        after,
        on_failure: false,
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
    s("stage:baseline", Env::Stage, Kind::Receipt, &[]),
    s(
        "stage:backup-restore-proof",
        Env::Stage,
        Kind::Receipt,
        &["stage:baseline"],
    ),
    s(
        "stage:preflight-live",
        Env::Stage,
        Kind::Receipt,
        &["stage:backup-restore-proof"],
    ),
    s(
        "stage:rehearse-twin",
        Env::Stage,
        Kind::Receipt,
        &["stage:backup-restore-proof"],
    ),
    s(
        "stage:rehearse-rollback",
        Env::Stage,
        Kind::Receipt,
        &["stage:rehearse-twin"],
    ),
    s(
        "stage:report",
        Env::Stage,
        Kind::Gate,
        &["stage:preflight-live", "stage:rehearse-rollback"],
    ),
    s("prod:baseline", Env::Prod, Kind::Receipt, &[]),
    s(
        "prod:backup-snapshot",
        Env::Prod,
        Kind::Check,
        &["prod:baseline"],
    ),
    s(
        "prod:preflight-live",
        Env::Prod,
        Kind::Receipt,
        &["prod:backup-snapshot"],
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
