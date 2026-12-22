//! `ccsd-audit-shipper`: the program is `ccsd_audit::programs::ccsd_audit_shipper`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ccsd_audit::programs::ccsd_audit_shipper(std::env::args_os().skip(1).collect())
}
