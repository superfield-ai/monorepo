//! `melt cred ROLE [ARGS...]`: runs CCSD's program of that role inside this process, unchanged.
//!
//! [`ROLES`] names each role and the CCSD entry point it calls. Everything after ROLE goes to that function as the
//! operating system gave it, and its status is `melt`'s. Melt reads none of the arguments, so it keeps no second
//! spelling of a CCSD command, and `--help` after a role is an argument like any other. Melt answers only for the
//! role word itself.
//!
//! The entry points take over the whole process: signal handlers, the umask, the terminal, standard input (the
//! contract is in `ccsd_core::programs` and `ccsd_audit::programs`). So [`run`] is called first in `main`, from the
//! main thread, before anything is read, printed or started. A secret typed or piped to `melt cred ctl` reaches only
//! CCSD's code.
//!
//! This module and `main` are the only code of Melt that links CCSD's programs (`tests/cred_link_boundary.rs`).
//!
//! Canonical doc: "The `melt cred` command" in `melt/docs/design/deploy.md`.

use std::ffi::OsString;
use std::process::ExitCode;

use ccsd_audit::programs as audit;
use ccsd_core::programs as core;

/// One role: its name here, the CCSD program it is, and that program's entry point.
struct Role {
    name: &'static str,
    program: &'static str,
    entry: fn(Vec<OsString>) -> ExitCode,
}

const fn role(
    name: &'static str,
    program: &'static str,
    entry: fn(Vec<OsString>) -> ExitCode,
) -> Role {
    Role {
        name,
        program,
        entry,
    }
}

/// Every program CCSD ships. A role is the program's name without `ccsd-`, and `ccsd` itself is `core`.
const ROLES: &[Role] = &[
    role("core", "ccsd", core::ccsd),
    role("ctl", "ccsd-ctl", core::ccsd_ctl),
    role("approver", "ccsd-approver", core::ccsd_approver),
    role("seal-service", "ccsd-seal-service", core::ccsd_seal_service),
    role("pg-broker", "ccsd-pg-broker", core::ccsd_pg_broker),
    role(
        "provider-broker",
        "ccsd-provider-broker",
        core::ccsd_provider_broker,
    ),
    role("proxy", "ccsd-proxy", core::ccsd_proxy),
    role("monitor", "ccsd-monitor", core::ccsd_monitor),
    role("mcp", "ccsd-mcp", core::ccsd_mcp),
    role(
        "audit-shipper",
        "ccsd-audit-shipper",
        audit::ccsd_audit_shipper,
    ),
    role("audit-sink", "ccsd-audit-sink", audit::ccsd_audit_sink),
    role(
        "audit-verifier",
        "ccsd-audit-verifier",
        audit::ccsd_audit_verifier,
    ),
    role(
        "checkpoint-store",
        "ccsd-checkpoint-store",
        audit::ccsd_checkpoint_store,
    ),
];

/// Runs `melt cred` with `args`, the arguments after the word `cred`.
pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let Some(word) = args.next() else {
        eprint!("{}", help());
        return ExitCode::from(2);
    };
    if word == "--help" {
        print!("{}", help());
        return ExitCode::SUCCESS;
    }
    match ROLES.iter().find(|r| word == r.name) {
        Some(role) => (role.entry)(args.collect()),
        None => {
            eprint!(
                "error: {:?} is no role of melt cred\n{}",
                word.to_string_lossy(),
                help()
            );
            ExitCode::from(2)
        }
    }
}

/// The usage line and the role table, one indented line per role.
fn help() -> String {
    let mut text = String::from(
        "usage: melt cred ROLE [ARGS...]\nRuns the CCSD program of ROLE with ARGS unchanged. ROLE and its program:\n",
    );
    for r in ROLES {
        text.push_str(&format!("  {:<17} {}\n", r.name, r.program));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program CCSD adds later has no role until it gets a row here.
    #[test]
    fn every_shipped_ccsd_program_has_one_role_named_after_it() {
        let mut shipped: Vec<&str> = core::PROGRAMS
            .iter()
            .chain(audit::PROGRAMS)
            .map(|p| p.0)
            .collect();
        let mut table: Vec<&str> = ROLES.iter().map(|r| r.program).collect();
        shipped.sort_unstable();
        table.sort_unstable();
        assert_eq!(table, shipped);
        for r in ROLES {
            let want = r.program.strip_prefix("ccsd-").unwrap_or("core");
            assert_eq!(r.name, want);
        }
    }
}
