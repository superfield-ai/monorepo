//! The programs of this crate as library entry points. Each file under
//! `src/bin/` is a `main` that calls one of these functions, and [`PROGRAMS`]
//! lists them by binary name.
//!
//! The contract of an entry function:
//!
//! - It is the whole program. It returns when the program would end, with the
//!   status the program would exit with. A panic on bad input is not caught.
//! - A process calls one entry function, once, from its main thread, before it
//!   starts any other thread or async runtime. The caller ends the process with
//!   the returned status.
//! - The caller does not read standard input. It does not write to standard
//!   output.
//! - The caller installs no signal handler and no panic hook.
//!
//! `args` is the argument list after the program name. An argument that is not
//! UTF-8 panics when the program reaches it, naming its position and not
//! printing it.

use std::ffi::OsString;
use std::process::ExitCode;

mod checkpoint_store;
mod shipper;
mod sink;
mod verifier;

pub use checkpoint_store::ccsd_checkpoint_store;
pub use shipper::ccsd_audit_shipper;
pub use sink::ccsd_audit_sink;
pub use verifier::ccsd_audit_verifier;

/// Every program of this crate: its binary name and its entry function.
#[allow(clippy::type_complexity)]
pub const PROGRAMS: &[(&str, fn(Vec<OsString>) -> ExitCode)] = &[
    ("ccsd-audit-shipper", ccsd_audit_shipper),
    ("ccsd-audit-sink", ccsd_audit_sink),
    ("ccsd-audit-verifier", ccsd_audit_verifier),
    ("ccsd-checkpoint-store", ccsd_checkpoint_store),
];

/// The arguments as strings, converted one at a time as they are read.
fn utf8(args: Vec<OsString>) -> impl Iterator<Item = String> {
    args.into_iter().enumerate().map(|(i, a)| {
        a.into_string()
            .unwrap_or_else(|_| panic!("argument {} is not UTF-8", i + 1))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[test]
    fn the_table_names_every_file_under_src_bin() {
        let dir = &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/src/bin"
        )
        .leak();
        let files: BTreeSet<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "rs"))
            .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        let table: BTreeSet<String> = super::PROGRAMS.iter().map(|p| p.0.to_string()).collect();
        assert_eq!(table.len(), super::PROGRAMS.len(), "a name is listed twice");
        let missing: Vec<_> = files.difference(&table).collect();
        let extra: Vec<_> = table.difference(&files).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "PROGRAMS is missing {missing:?} and has extra {extra:?}"
        );
    }
}
