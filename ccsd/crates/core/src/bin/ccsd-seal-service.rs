//! The `ccsd-seal-service` program. Its code is `ccsd_core::programs::ccsd_seal_service`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_seal_service(std::env::args_os().skip(1).collect())
}
