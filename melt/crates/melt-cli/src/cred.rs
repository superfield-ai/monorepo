//! `melt cred ROLE [ARGS...]`: runs CCSD's program of that role inside this process.
//!
//! [`ROLES`] names each role and the CCSD entry point it calls. Melt fills in the flags the project's settings file
//! holds and the user left out ([`settings`], [`fill`]). Everything after ROLE follows them as the operating system
//! gave it, and the program's status is `melt`'s. Melt keeps no second spelling of a CCSD command, and `--help` after
//! a role is an argument like any other. Melt answers for its own words before ROLE, the role word and the settings
//! file.
//!
//! The entry points take over the whole process: signal handlers, the umask, the terminal, standard input (the
//! contract is in `ccsd_core::programs` and `ccsd_audit::programs`). So [`run`] is called first in `main`, from the
//! main thread. Before the call it reads the settings file and nothing else, and it prints nothing. A secret typed or
//! piped to `melt cred ctl` reaches only CCSD's code.
//!
//! This module and `main` are the only code of Melt that links CCSD's programs (`tests/cred_link_boundary.rs`).
//!
//! Canonical doc: "The `melt cred` command" and "Project settings for `melt cred`" in `melt/docs/design/deploy.md`.

mod fill;
pub(crate) mod settings;

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ccsd_audit::programs as audit;
use ccsd_core::programs as core;

/// One role: its name here, the CCSD program it is, and that program's entry point.
struct Role {
    name: &'static str,
    program: &'static str,
    entry: fn(Vec<OsString>) -> ExitCode,
}

const fn role(
    name: &'static str,
    program: &'static str,
    entry: fn(Vec<OsString>) -> ExitCode,
) -> Role {
    Role {
        name,
        program,
        entry,
    }
}

/// Every program CCSD ships. A role is the program's name without `ccsd-`, and `ccsd` itself is `core`.
const ROLES: &[Role] = &[
    role("core", "ccsd", core::ccsd),
    role("ctl", "ccsd-ctl", core::ccsd_ctl),
    role("approver", "ccsd-approver", core::ccsd_approver),
    role("seal-service", "ccsd-seal-service", core::ccsd_seal_service),
    role("pg-broker", "ccsd-pg-broker", core::ccsd_pg_broker),
    role(
        "provider-broker",
        "ccsd-provider-broker",
        core::ccsd_provider_broker,
    ),
    role("proxy", "ccsd-proxy", core::ccsd_proxy),
    role("monitor", "ccsd-monitor", core::ccsd_monitor),
    role("mcp", "ccsd-mcp", core::ccsd_mcp),
    role(
        "audit-shipper",
        "ccsd-audit-shipper",
        audit::ccsd_audit_shipper,
    ),
    role("audit-sink", "ccsd-audit-sink", audit::ccsd_audit_sink),
    role(
        "audit-verifier",
        "ccsd-audit-verifier",
        audit::ccsd_audit_verifier,
    ),
    role(
        "checkpoint-store",
        "ccsd-checkpoint-store",
        audit::ccsd_checkpoint_store,
    ),
];

/// Whether `word` names a role.
pub(crate) fn is_role(word: &str) -> bool {
    ROLES.iter().any(|r| r.name == word)
}

/// The words that make `melt` CCSD's program of `role` with no settings file read, in front of that program's own
/// arguments. `melt dev` and `melt deploy` start each CCSD role with them.
pub const fn leading_words(role: &'static str) -> [&'static str; 3] {
    ["cred", "--no-settings", role]
}

/// Melt's own words, between `cred` and ROLE. They never reach CCSD.
#[derive(Default)]
struct Options {
    settings: Option<PathBuf>,
    no_settings: bool,
    show: bool,
}

/// Runs `melt cred` with `args`, the arguments after the word `cred`.
pub fn run(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut options = Options::default();
    let word = loop {
        let Some(word) = args.next() else {
            eprint!("{}", help());
            return ExitCode::from(2);
        };
        match word.to_str() {
            Some("--help") => {
                print!("{}", help());
                return ExitCode::SUCCESS;
            }
            Some("--settings") => match args.next() {
                Some(file) if options.settings.is_none() => options.settings = Some(file.into()),
                Some(_) => return refuse("--settings is given twice"),
                None => return refuse("--settings needs a FILE"),
            },
            Some("--no-settings") => options.no_settings = true,
            Some("--show") => options.show = true,
            _ => break word,
        }
    };
    let Some(role) = ROLES.iter().find(|r| word == r.name) else {
        eprint!(
            "error: {:?} is no role of melt cred\n{}",
            word.to_string_lossy(),
            help()
        );
        return ExitCode::from(2);
    };
    let filled = load(&options)
        .and_then(|s| fill::fill(role.name, &s, args.collect(), std::env::current_exe));
    match filled {
        Err(e) => refuse(&e),
        Ok(args) if options.show => show(&args),
        Ok(args) => (role.entry)(args),
    }
}

/// Melt's own refusal, before any CCSD code runs.
fn refuse(why: &str) -> ExitCode {
    eprintln!("melt cred: {why}");
    ExitCode::from(2)
}

/// The settings the options name. Only the file at the default place may be absent.
fn load(options: &Options) -> Result<settings::Settings, String> {
    match (&options.settings, options.no_settings) {
        (Some(_), true) => Err("--settings and --no-settings exclude each other".into()),
        (Some(file), false) => settings::read(file)?
            .ok_or_else(|| format!("{}: there is no such file", file.display())),
        (None, true) => Ok(settings::Settings::default()),
        (None, false) => Ok(settings::read(Path::new(settings::DEFAULT_FILE))?.unwrap_or_default()),
    }
}

/// Prints `args` as they are, one per line.
fn show(args: &[OsString]) -> ExitCode {
    let mut text = Vec::new();
    for a in args {
        text.extend_from_slice(a.as_bytes());
        text.push(b'\n');
    }
    match std::io::stdout().write_all(&text) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("melt cred: --show: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The usage line, Melt's own words and the role table, one indented line per role.
fn help() -> String {
    let mut text = format!(
        "usage: melt cred [--settings FILE | --no-settings] [--show] ROLE [ARGS...]\n\
         Runs the CCSD program of ROLE with ARGS unchanged, after the flags ARGS leave out and the project's settings hold.\n\
         The settings are in FILE, or in {} when it exists. --no-settings reads no file.\n\
         --show prints the arguments the program would get, one per line, and runs nothing.\n\
         ROLE and its program:\n",
        settings::DEFAULT_FILE
    );
    for r in ROLES {
        text.push_str(&format!("  {:<17} {}\n", r.name, r.program));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program CCSD adds later has no role until it gets a row here.
    #[test]
    fn every_shipped_ccsd_program_has_one_role_named_after_it() {
        let mut shipped: Vec<&str> = core::PROGRAMS
            .iter()
            .chain(audit::PROGRAMS)
            .map(|p| p.0)
            .collect();
        let mut table: Vec<&str> = ROLES.iter().map(|r| r.program).collect();
        shipped.sort_unstable();
        table.sort_unstable();
        assert_eq!(table, shipped);
        for r in ROLES {
            let want = r.program.strip_prefix("ccsd-").unwrap_or("core");
            assert_eq!(r.name, want);
        }
    }
}
