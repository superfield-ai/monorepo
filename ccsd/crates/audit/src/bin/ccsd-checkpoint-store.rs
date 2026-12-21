//! `ccsd-checkpoint-store`: the program is `ccsd_audit::programs::ccsd_checkpoint_store`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ccsd_audit::programs::ccsd_checkpoint_store(std::env::args_os().skip(1).collect())
}
