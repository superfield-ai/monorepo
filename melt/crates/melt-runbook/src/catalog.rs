//! The fixed step catalogs (design: docs/design/runbooks.md, "Runbook kinds").
//! `CATALOG` is the one every upgrade runbook contains. `KIND_STEPS` holds the shorter catalog of each other kind,
//! which runs in one environment. A runbook may add steps. It may never remove one, change its environment, or change
//! its kind. An `operation` is the one single-environment kind that may target prod (owner decision, 5 November 2026).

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

/// The seven runbook kinds. A runbook's kind decides which catalog it must contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunbookKind {
    /// Bring a new host up: runtime, derived secrets, seeded database.
    Initialization,
    /// Put one artifact digest on a host that was initialized.
    Deployment,
    /// Move a running app to a new digest through ci, stage, and prod. The only kind that may change what runs in prod.
    Upgrade,
    /// Recreate an environment's services from the deploy spec, keeping its data.
    Rebuild,
    /// Restore a labeled snapshot over an environment's data.
    BackupRestore,
    /// Bring a broken environment back to its last known-good digest and data.
    Recovery,
    /// A routine operator action on one environment, prod included, such as adding or disabling an app user with the
    /// app's own admin command: a gate a person approves, then the app's run steps, then a check.
    Operation,
}

impl RunbookKind {
    /// No kind name followed by a dash starts another kind's name, so `of_runbook` never depends on this order.
    pub const ALL: [RunbookKind; 7] = [
        RunbookKind::Initialization,
        RunbookKind::Deployment,
        RunbookKind::Upgrade,
        RunbookKind::Rebuild,
        RunbookKind::BackupRestore,
        RunbookKind::Recovery,
        RunbookKind::Operation,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Initialization => "initialization",
            Self::Deployment => "deployment",
            Self::Upgrade => "upgrade",
            Self::Rebuild => "rebuild",
            Self::BackupRestore => "backup-restore",
            Self::Recovery => "recovery",
            Self::Operation => "operation",
        }
    }

    pub fn parse(s: &str) -> Option<RunbookKind> {
        Self::ALL.into_iter().find(|k| k.name() == s)
    }

    /// The kind a runbook's `name` declares: the name is the kind, or starts with the kind and a dash
    /// (`deployment`, `deployment-dev-host`). Any other name is an `upgrade`, the shape every runbook had before
    /// kinds existed. The name is the one field that says it, because a runbook stays a workctl flow with no extra keys.
    pub fn of_runbook(name: &str) -> RunbookKind {
        Self::ALL
            .into_iter()
            .find(|k| {
                name == k.name()
                    || name
                        .strip_prefix(k.name())
                        .is_some_and(|rest| rest.starts_with('-'))
            })
            .unwrap_or(RunbookKind::Upgrade)
    }

    /// Whether this kind may have `env:prod` steps: an upgrade, through its ci, stage, prod chain, and an operation,
    /// behind its gate (owner decision, 5 November 2026).
    pub fn may_touch_production(self) -> bool {
        matches!(self, RunbookKind::Upgrade | RunbookKind::Operation)
    }
}

/// One step of a single-environment kind. Its id is `<env>:<name>` in the environment the runbook targets.
pub struct KindStep {
    pub name: &'static str,
    pub kind: Kind,
    /// Names of steps in the same kind that must come before this one.
    pub after: &'static [&'static str],
    pub max_receipt_hours: Option<u32>,
}

const fn k(name: &'static str, kind: Kind, after: &'static [&'static str]) -> KindStep {
    KindStep {
        name,
        kind,
        after,
        max_receipt_hours: None,
    }
}

const fn k2(name: &'static str, after: &'static [&'static str]) -> KindStep {
    KindStep {
        max_receipt_hours: Some(2),
        ..k(name, Kind::Receipt, after)
    }
}

const INITIALIZATION: &[KindStep] = &[
    k("host-readiness", Kind::Check, &[]),
    k("init-secrets", Kind::Receipt, &["host-readiness"]),
    k("seed-database", Kind::Receipt, &["init-secrets"]),
    k("verify-health", Kind::Check, &["seed-database"]),
];

const DEPLOYMENT: &[KindStep] = &[
    k("image-provenance", Kind::Check, &[]),
    k("preflight", Kind::Check, &["image-provenance"]),
    k("deploy", Kind::Run, &["preflight"]),
    k("verify-postflight", Kind::Check, &["deploy"]),
];

const REBUILD: &[KindStep] = &[
    k2("baseline", &[]),
    k("backup-snapshot", Kind::Check, &["baseline"]),
    k("teardown", Kind::Run, &["backup-snapshot"]),
    k("deploy", Kind::Run, &["teardown"]),
    k("verify-postflight", Kind::Check, &["deploy"]),
];

const BACKUP_RESTORE: &[KindStep] = &[
    k2("baseline", &[]),
    k("backup-snapshot", Kind::Check, &["baseline"]),
    k("authorize-restore", Kind::Gate, &["backup-snapshot"]),
    k("restore", Kind::Run, &["authorize-restore"]),
    k("verify-postflight", Kind::Check, &["restore"]),
];

const RECOVERY: &[KindStep] = &[
    k2("baseline", &[]),
    k("authorize-recovery", Kind::Gate, &["baseline"]),
    k("restore-known-good", Kind::Run, &["authorize-recovery"]),
    k("verify-postflight", Kind::Check, &["restore-known-good"]),
    k("report", Kind::Gate, &["verify-postflight"]),
];

/// An operation's fixed steps. The app's own run steps go between them: validate requires at least one, each after
/// the gate, and the check after every one.
const OPERATION: &[KindStep] = &[
    k("authorize-operation", Kind::Gate, &[]),
    k("verify-operation", Kind::Check, &["authorize-operation"]),
];

/// The gate of an operation, which every run step follows.
pub const OPERATION_GATE: &str = "authorize-operation";
/// The check of an operation, which follows every run step.
pub const OPERATION_CHECK: &str = "verify-operation";

/// The catalog of a single-environment kind. `None` for an upgrade, whose catalog is `CATALOG`.
pub fn kind_steps(kind: RunbookKind) -> Option<&'static [KindStep]> {
    match kind {
        RunbookKind::Upgrade => None,
        RunbookKind::Initialization => Some(INITIALIZATION),
        RunbookKind::Deployment => Some(DEPLOYMENT),
        RunbookKind::Rebuild => Some(REBUILD),
        RunbookKind::BackupRestore => Some(BACKUP_RESTORE),
        RunbookKind::Recovery => Some(RECOVERY),
        RunbookKind::Operation => Some(OPERATION),
    }
}

/// A step a runbook of some kind must contain, with its id resolved to an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredStep {
    pub id: String,
    pub env: Env,
    pub kind: Kind,
    pub cutover: bool,
    pub after: Vec<String>,
    pub on_failure: bool,
    pub max_receipt_hours: Option<u32>,
}

/// Every step a runbook of `kind` must contain. `env` is the one environment a single-environment kind targets.
/// An upgrade ignores it: its catalog spans ci, stage, and prod.
pub fn required_steps(kind: RunbookKind, env: Env) -> Vec<RequiredStep> {
    match kind_steps(kind) {
        None => CATALOG
            .iter()
            .map(|c| RequiredStep {
                id: c.id.to_string(),
                env: c.env,
                kind: c.kind,
                cutover: c.cutover,
                after: c.after.iter().map(|a| a.to_string()).collect(),
                on_failure: c.on_failure,
                max_receipt_hours: c.max_receipt_hours,
            })
            .collect(),
        Some(steps) => steps
            .iter()
            .map(|s| RequiredStep {
                id: format!("{}:{}", env.name(), s.name),
                env,
                kind: s.kind,
                // Approving an operation on prod needs the cutover scope, the same as approving an upgrade's cutover.
                cutover: kind == RunbookKind::Operation && env == Env::Prod && s.kind == Kind::Gate,
                after: s
                    .after
                    .iter()
                    .map(|a| format!("{}:{a}", env.name()))
                    .collect(),
                on_failure: false,
                max_receipt_hours: s.max_receipt_hours,
            })
            .collect(),
    }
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
    fn every_kind_names_its_own_steps_in_order_and_parses_from_its_name() {
        for kind in RunbookKind::ALL {
            assert_eq!(RunbookKind::parse(kind.name()), Some(kind));
            assert_eq!(RunbookKind::of_runbook(kind.name()), kind);
            assert_eq!(RunbookKind::of_runbook(&format!("{}-x", kind.name())), kind);
            let Some(steps) = kind_steps(kind) else {
                assert_eq!(kind, RunbookKind::Upgrade);
                continue;
            };
            let mut seen = HashSet::new();
            for s in steps {
                for a in s.after {
                    assert!(
                        seen.contains(a),
                        "{}: {} names {a} before it",
                        kind.name(),
                        s.name
                    );
                }
                assert!(seen.insert(s.name), "{}: duplicate {}", kind.name(), s.name);
                assert!(s.max_receipt_hours.is_none() || s.kind == Kind::Receipt);
            }
        }
        assert_eq!(
            RunbookKind::of_runbook("app-upgrade-v1.4.x"),
            RunbookKind::Upgrade
        );
        assert_eq!(RunbookKind::of_runbook("deploymentx"), RunbookKind::Upgrade);
        assert!(RunbookKind::ALL.iter().all(|k| k.may_touch_production()
            == matches!(k, RunbookKind::Upgrade | RunbookKind::Operation)));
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
