//! The shipped programs of `ccsd-core`, one public function each. A binary
//! under `src/bin/` is one call of its function, so another program can run
//! the same code unchanged. [`PROGRAMS`] lists every one by binary name.
//!
//! The contract of an entry function:
//!
//! - `args` is the argument list after the program name.
//! - It is the whole program. It returns when the program would end, with the
//!   status the program would exit with.
//! - A process calls one entry function, once, from its main thread, before it
//!   starts any other thread or async runtime. The caller ends the process with
//!   the returned status.
//! - The caller does not read standard input. It does not write to standard
//!   output.
//! - The caller installs no signal handler and no panic hook.
//!
//! The rules hold because a program changes state of the whole process: signal
//! handlers, the signal mask of its thread, the umask, the terminal, the
//! dumpable flag, the rustls provider and, for some, a tokio runtime of its own.
//!
//! An argument that is not UTF-8 makes `ccsd-ctl` refuse with status 2. Every
//! other program panics (status 101) naming the argument's position, never its
//! bytes.

use std::ffi::OsString;
use std::process::ExitCode;

pub(crate) mod ccsd;
mod ccsd_approver;
mod ccsd_ctl;
mod ccsd_mcp;
mod ccsd_monitor;
mod ccsd_pg_broker;
mod ccsd_provider_broker;
mod ccsd_proxy;
mod ccsd_seal_service;

pub use ccsd::ccsd;
pub use ccsd_approver::ccsd_approver;
pub use ccsd_ctl::ccsd_ctl;
pub use ccsd_mcp::ccsd_mcp;
pub use ccsd_monitor::ccsd_monitor;
pub use ccsd_pg_broker::ccsd_pg_broker;
pub use ccsd_provider_broker::ccsd_provider_broker;
pub use ccsd_proxy::ccsd_proxy;
pub use ccsd_seal_service::ccsd_seal_service;

/// Every shipped program: its binary name and its entry function. The names
/// are those of [`crate::artifacts::BINARIES`].
#[allow(clippy::type_complexity)]
pub const PROGRAMS: &[(&str, fn(Vec<OsString>) -> ExitCode)] = &[
    ("ccsd", ccsd),
    ("ccsd-pg-broker", ccsd_pg_broker),
    ("ccsd-monitor", ccsd_monitor),
    ("ccsd-proxy", ccsd_proxy),
    ("ccsd-provider-broker", ccsd_provider_broker),
    ("ccsd-mcp", ccsd_mcp),
    ("ccsd-seal-service", ccsd_seal_service),
    ("ccsd-ctl", ccsd_ctl),
    ("ccsd-approver", ccsd_approver),
];

/// The arguments as text, converted as each one is read, so a program refuses
/// an earlier bad argument first. The bytes are never shown: they may be a
/// value typed by mistake.
fn utf8_args(args: Vec<OsString>) -> impl Iterator<Item = String> {
    args.into_iter().enumerate().map(|(i, a)| {
        a.into_string()
            .unwrap_or_else(|_| panic!("argument {} is not UTF-8 (not shown)", i + 1))
    })
}

#[cfg(test)]
mod tests;
