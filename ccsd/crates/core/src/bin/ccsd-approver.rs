//! The `ccsd-approver` program. Its code is `ccsd_core::programs::ccsd_approver`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_approver(std::env::args_os().skip(1).collect())
}
