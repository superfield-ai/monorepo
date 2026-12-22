//! The `ccsd-mcp` program. Its code is `ccsd_core::programs::ccsd_mcp`.

fn main() -> std::process::ExitCode {
    ccsd_core::programs::ccsd_mcp(std::env::args_os().skip(1).collect())
}
