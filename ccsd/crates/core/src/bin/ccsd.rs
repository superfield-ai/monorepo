//! The `ccsd` program. Its code is `ccsd_core::programs::ccsd`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd(std::env::args_os().skip(1).collect())
}
