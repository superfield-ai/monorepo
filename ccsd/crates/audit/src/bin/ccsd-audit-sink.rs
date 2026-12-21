//! `ccsd-audit-sink`: the program is `ccsd_audit::programs::ccsd_audit_sink`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ccsd_audit::programs::ccsd_audit_sink(std::env::args_os().skip(1).collect())
}
