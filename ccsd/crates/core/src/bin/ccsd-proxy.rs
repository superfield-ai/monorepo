//! The `ccsd-proxy` program. Its code is `ccsd_core::programs::ccsd_proxy`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_proxy(std::env::args_os().skip(1).collect())
}
