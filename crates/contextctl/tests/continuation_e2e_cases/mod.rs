//! The case recorder for `continuation_e2e.rs`: the declared matrix, the
//! deployment labels each case runs under, and the record of what actually
//! executed. Kept beside the test rather than inside it so the list of cases
//! a reader has to check against §13 is one short file.

#![allow(dead_code)]

/// The deployment labels. A label is part of the evidence: the same case
/// proves different things in a deployment with a separate service identity
/// and in one where the account that runs the agent owns the store.
pub const PROTECTED: &str = "protected-service";
pub const DEVELOPER: &str = "developer-same-account";

/// What the protected deployment limits, as the handshake and the custody
/// cases are asked to show. Printed with the case table, so a reader of a
/// run knows which guarantees were in force while it passed.
pub const PROTECTED_LIMITS: &[&str] = &[
    "flowd runs as its own system user; the worker is only in flowd-clients",
    "the authoritative namespace store is reachable only through the service",
];
/// What the developer deployment does not claim.
pub const DEVELOPER_LIMITS: &[&str] = &[
    "cooperative authority only: the account that runs the adapter owns the store",
    "no separate service identity, so no custody boundary to cross",
];

/// Every case this test must execute, with the deployment it runs in. A run
/// that executed fewer fails: an e2e test that quietly stopped covering a
/// recovery path is the failure mode this list exists to catch.
pub const DECLARED_CASES: &[(&str, &str)] = &[
    ("protected-separate-identity", PROTECTED),
    ("coding-adapter-drives-the-protected-deployment", PROTECTED),
    ("worker-crash-recovered", PROTECTED),
    ("publication-retry-idempotent", PROTECTED),
    ("continuous-intake-under-reads", PROTECTED),
    ("portable-workspace-recovered", PROTECTED),
    ("source-and-policy-change-revalidated", PROTECTED),
    ("unauthorized-evidence-refused", PROTECTED),
    ("cross-scope-access-denied", PROTECTED),
    ("executor-crash-recovered", PROTECTED),
    ("cancellation-race-resolved-once", PROTECTED),
    ("flowd-crash-recovered", PROTECTED),
    ("service-identity-removed-on-teardown", PROTECTED),
    ("developer-profile-coding-session", DEVELOPER),
    ("unauthorized-evidence-refused", DEVELOPER),
];

/// The run names where the executed-case record goes, as this project's CI
/// command does. Absent, the record lands under the build directory.
pub const RECORD_PATH_ENV: &str = "CONTEXTCTL_E2E_CASE_RECORD";

/// The file name of the record under the build directory.
pub const RECORD_NAME: &str = "continuation-e2e-cases.md";

/// Where this run keeps its executed-case record: the path the run named
/// (`explicit`, from [`RECORD_PATH_ENV`]), and a file in `build_dir`
/// otherwise.
///
/// `e2e-case-record-out-of-repo-root`: the record used to be written beside
/// the run's CI report, which forgectl puts in the worktree root — so every
/// CI run left an untracked `continuation-e2e-cases.md` in the checkout and
/// could dirty a worktree before a merge. The build directory is ignored by
/// git, and a run that wants the record to outlive its ephemeral build
/// directory names a path instead of having one guessed for it.
pub fn record_destination(
    build_dir: &std::path::Path,
    explicit: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    match explicit.filter(|named| !named.is_empty()) {
        Some(named) => std::path::PathBuf::from(named),
        None => build_dir.join(RECORD_NAME),
    }
}

pub type Outcome = Result<(), String>;

pub fn check(condition: bool, why: impl Into<String>) -> Outcome {
    if condition {
        Ok(())
    } else {
        Err(why.into())
    }
}

/// One case's result, with the deployment it ran in.
pub struct Executed {
    name: &'static str,
    deployment: &'static str,
    outcome: Outcome,
}

/// The named cases this run executed. Every case is recorded whether it
/// passed or failed, so one broken recovery path names itself instead of
/// hiding the rest of the matrix.
pub struct Cases {
    executed: Vec<Executed>,
}

impl Cases {
    pub fn new() -> Cases {
        Cases {
            executed: Vec::new(),
        }
    }

    /// Print the case about to run: libtest keeps a failing test's output, so
    /// a panic inside a support helper is attributed to this line.
    pub fn running(name: &str, deployment: &str) {
        eprintln!("case {name} ({deployment}): running");
    }

    pub fn record(&mut self, name: &'static str, deployment: &'static str, outcome: Outcome) {
        match &outcome {
            Ok(()) => eprintln!("case {name} ({deployment}): passed"),
            Err(why) => eprintln!("case {name} ({deployment}): FAILED: {why}"),
        }
        self.executed.push(Executed {
            name,
            deployment,
            outcome,
        });
    }

    pub fn table(&self) -> String {
        let mut out = String::from("| case | deployment | result |\n|---|---|---|\n");
        for e in &self.executed {
            let result = match &e.outcome {
                Ok(()) => "passed".to_string(),
                Err(why) => format!("failed: {why}"),
            };
            out.push_str(&format!("| {} | {} | {result} |\n", e.name, e.deployment));
        }
        out.push_str(&format!(
            "\nprotected limits: {}\ndeveloper limits: {}\n",
            PROTECTED_LIMITS.join("; "),
            DEVELOPER_LIMITS.join("; ")
        ));
        out
    }

    /// Write the table where the run keeps its evidence. libtest discards a
    /// *passing* test's output, so printing the table is no record of a green
    /// run: this file is. `destination` comes from [`record_destination`];
    /// nothing here derives a path of its own, so the one place that decides
    /// where the record lands is a function a test can check.
    pub fn write_record(&self, destination: &std::path::Path) -> Option<std::path::PathBuf> {
        if let Some(directory) = destination.parent() {
            let _ = std::fs::create_dir_all(directory);
        }
        let path = destination.to_path_buf();
        match std::fs::write(&path, self.table()) {
            Ok(()) => {
                eprintln!("recorded the executed cases in {}", path.display());
                Some(path)
            }
            Err(e) => {
                eprintln!(
                    "cannot record the executed cases in {}: {e}",
                    path.display()
                );
                None
            }
        }
    }

    /// Every declared case executed, and every executed case passed.
    pub fn require_complete_and_green(&self) {
        let missing: Vec<String> = DECLARED_CASES
            .iter()
            .filter(|(name, deployment)| {
                !self
                    .executed
                    .iter()
                    .any(|e| e.name == *name && e.deployment == *deployment)
            })
            .map(|(name, deployment)| format!("{name} ({deployment})"))
            .collect();
        let failed: Vec<String> = self
            .executed
            .iter()
            .filter_map(|e| {
                e.outcome
                    .as_ref()
                    .err()
                    .map(|why| format!("{} ({}): {why}", e.name, e.deployment))
            })
            .collect();
        eprintln!("{}", self.table());
        assert!(
            missing.is_empty(),
            "declared cases that never executed:\n  {}",
            missing.join("\n  ")
        );
        assert!(
            failed.is_empty(),
            "cases that failed:\n  {}",
            failed.join("\n  ")
        );
    }
}

/// The recorder's own defeat test. The end-to-end cases need a container to
/// run in; this does not, so the one thing that must never break — a broken
/// recovery path passing quietly — is proven everywhere the suite runs.
#[cfg(test)]
mod tests {
    use super::*;

    fn message(payload: Box<dyn std::any::Any + Send>) -> String {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    /// Run `f` with the panic output suppressed, and return what it said.
    fn refusal(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = std::panic::catch_unwind(f);
        std::panic::set_hook(previous);
        message(outcome.expect_err("the run was supposed to be refused"))
    }

    fn all_green() -> Cases {
        let mut cases = Cases::new();
        for (name, deployment) in DECLARED_CASES {
            cases.record(name, deployment, Ok(()));
        }
        cases
    }

    #[test]
    fn every_declared_case_green_is_the_only_passing_run() {
        all_green().require_complete_and_green();
    }

    #[test]
    fn one_broken_recovery_path_fails_the_run_by_name() {
        let mut cases = Cases::new();
        for (name, deployment) in DECLARED_CASES {
            let outcome = if *name == "flowd-crash-recovered" {
                Err("the restarted daemon lost the admitted attempt".to_string())
            } else {
                Ok(())
            };
            cases.record(name, deployment, outcome);
        }
        let refused = refusal(move || cases.require_complete_and_green());
        assert!(refused.contains("cases that failed"), "{refused}");
        assert!(refused.contains("flowd-crash-recovered"), "{refused}");
        assert!(
            refused.contains("the restarted daemon lost the admitted attempt"),
            "{refused}"
        );
    }

    #[test]
    fn a_declared_case_that_never_executed_fails_the_run_by_name() {
        let mut cases = Cases::new();
        for (name, deployment) in DECLARED_CASES {
            if *name != "cancellation-race-resolved-once" {
                cases.record(name, deployment, Ok(()));
            }
        }
        let refused = refusal(move || cases.require_complete_and_green());
        assert!(
            refused.contains("declared cases that never executed"),
            "{refused}"
        );
        assert!(
            refused.contains("cancellation-race-resolved-once"),
            "{refused}"
        );
    }

    /// `e2e-case-record-out-of-repo-root`: the destination is under the build
    /// directory, which git ignores — never the repository root, where the
    /// record used to be written beside the run's CI report and left an
    /// untracked file in the checkout.
    #[test]
    fn the_record_lands_under_the_build_directory_and_never_in_the_checkout() {
        // A directory of this test's own under the build directory, so the
        // write here cannot race the real run's record beside it.
        let build = std::path::Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join("default-record");
        let destination = record_destination(&build, None);
        assert_eq!(destination, build.join(RECORD_NAME), "{destination:?}");
        // The repository root of this checkout: the nearest ancestor of the
        // crate's manifest directory that holds `.git`. That is the monorepo
        // root since ctl moved to `ctl/`. Nothing the recorder derives may land
        // there.
        let checkout = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .expect("a checkout root above crates/contextctl");
        assert_ne!(
            destination.parent(),
            Some(checkout),
            "the record would dirty the checkout at {}",
            checkout.display()
        );

        let written = all_green()
            .write_record(&destination)
            .expect("the record is written");
        assert_eq!(written, destination);
        let table = std::fs::read_to_string(&written).expect("read the record back");
        assert!(table.contains("flowd-crash-recovered"), "{table}");
        assert!(
            !checkout.join(RECORD_NAME).exists(),
            "{} is in the checkout",
            RECORD_NAME
        );
    }

    /// A run that wants the record to outlive its build directory names a
    /// path — this project's CI does, so a green run still records the cases.
    #[test]
    fn a_run_that_names_a_path_gets_the_record_exactly_there() {
        let build = std::path::Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        );
        let named = build.join("named-record").join("cases.md");
        let destination = record_destination(build, Some(named.as_os_str()));
        assert_eq!(destination, named);
        let written = all_green()
            .write_record(&destination)
            .expect("the named directory is created and the record written");
        assert_eq!(written, named);
        let table = std::fs::read_to_string(&written).expect("read the record back");
        for (name, deployment) in DECLARED_CASES {
            assert!(table.contains(name), "{name} is not in the record");
            assert!(table.contains(deployment), "{deployment} is missing");
        }
    }

    /// An unset variable reaches the recorder as an empty value through some
    /// shells; that is no path, so the build directory still decides.
    #[test]
    fn an_empty_named_path_falls_back_to_the_build_directory() {
        let build = std::path::Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        );
        let empty = std::ffi::OsString::new();
        assert_eq!(
            record_destination(build, Some(empty.as_os_str())),
            build.join(RECORD_NAME)
        );
    }

    #[test]
    fn the_recorded_table_names_every_case_with_its_deployment_and_the_limits() {
        let table = all_green().table();
        for (name, deployment) in DECLARED_CASES {
            assert!(table.contains(name), "{name} is not in the table");
            assert!(
                table.contains(deployment),
                "{deployment} is not in the table"
            );
        }
        assert!(table.contains("cooperative authority only"), "{table}");
        assert!(table.contains("its own system user"), "{table}");
    }
}
