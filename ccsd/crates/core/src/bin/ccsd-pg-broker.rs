//! The `ccsd-pg-broker` program. Its code is `ccsd_core::programs::ccsd_pg_broker`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_pg_broker(std::env::args_os().skip(1).collect())
}
