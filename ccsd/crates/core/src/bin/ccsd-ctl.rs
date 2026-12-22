//! The `ccsd-ctl` program. Its code is `ccsd_core::programs::ccsd_ctl`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_ctl(std::env::args_os().skip(1).collect())
}
