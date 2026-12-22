//! `ccsd-audit-verifier`: the program is `ccsd_audit::programs::ccsd_audit_verifier`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ccsd_audit::programs::ccsd_audit_verifier(std::env::args_os().skip(1).collect())
}
