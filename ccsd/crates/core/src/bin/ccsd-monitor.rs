//! The `ccsd-monitor` program. Its code is `ccsd_core::programs::ccsd_monitor`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_monitor(std::env::args_os().skip(1).collect())
}
