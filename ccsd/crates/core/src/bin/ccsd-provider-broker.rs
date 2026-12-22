//! The `ccsd-provider-broker` program. Its code is `ccsd_core::programs::ccsd_provider_broker`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_provider_broker(std::env::args_os().skip(1).collect())
}
