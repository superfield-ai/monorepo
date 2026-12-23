//! `ccsd-ctl install plan`, `install check` and `install check-program`
//! (ADR 0030).
//!
//! In its own module because `programs/ccsd_ctl.rs` is near the source line ceiling.
//! `plan` prints the operator's root commands and runs none. `check` reads the
//! real host as the invoking user and exits non-zero when a control fails.
//! `check-program` reads one program file, for a host with no store, such as
//! the seal host.

use crate::install::{self, HostFacts, PlanPrograms, RealFacts, Spec};
use crate::shipper::{sibling_path, SHIPPER_PROGRAM};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "install plan --core-user NAME --service-user NAME --store-dir DIR \
--socket PATH [--ccsd PATH] [--ccsd-arg ARG ...] [--audit-shipper-bin PATH] [--ctl PATH] \
[--ctl-arg ARG ...] | install check --service-uid UID --store-dir DIR --socket PATH \
[--audit-shipper-bin PATH] [--pg-broker-bin PATH] [--proxy-bin PATH] [--monitor-bin PATH] | \
install check-program [--program PATH]";

/// The flags of `install check` that name a child role's program, besides
/// `--audit-shipper-bin`. A role with no flag is not inspected.
const ROLE_FLAGS: [&str; 3] = ["--pg-broker-bin", "--proxy-bin", "--monitor-bin"];

/// Why a command failed: a usage error (exit 2) or a failed control (exit 1).
pub enum Failure {
    Usage(String),
    Controls(String),
}

/// Every flag and its value, in the order given.
struct Flags(Vec<(String, String)>);

impl Flags {
    fn parse(args: &[String]) -> Result<Flags, Failure> {
        let mut v = Vec::new();
        let mut it = args.iter();
        while let Some(k) = it.next() {
            let value = it
                .next()
                .ok_or_else(|| Failure::Usage(format!("{k} needs a value")))?;
            v.push((k.clone(), value.clone()));
        }
        Ok(Flags(v))
    }

    /// The value of a flag given once. The last one counts.
    fn get(&self, flag: &str) -> Option<&str> {
        let last = self.0.iter().rev().find(|(k, _)| k == flag);
        last.map(|(_, v)| v.as_str())
    }

    fn need(&self, flag: &str) -> Result<&str, Failure> {
        self.get(flag)
            .ok_or_else(|| Failure::Usage(format!("{flag} is required")))
    }

    /// The value of an optional flag, refused by name when it is empty.
    fn not_empty(&self, flag: &str) -> Result<Option<&str>, Failure> {
        match self.get(flag) {
            Some("") => Err(Failure::Usage(format!("{flag} needs a path"))),
            v => Ok(v),
        }
    }

    /// Every value of a flag that repeats, in order. An empty one is refused.
    fn words(&self, flag: &str) -> Result<Vec<String>, Failure> {
        let given = self.0.iter().filter(|(k, _)| k == flag);
        let words: Vec<String> = given.map(|(_, v)| v.clone()).collect();
        if words.iter().any(String::is_empty) {
            return Err(Failure::Usage(format!(
                "{flag} needs an argument that is not empty"
            )));
        }
        Ok(words)
    }
}

/// Runs an `install` command. `args` follow the word `install`.
pub fn run(args: &[String]) -> Result<(), Failure> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(Failure::Usage(
            "install needs plan, check or check-program".into(),
        ));
    };
    let f = Flags::parse(rest)?;
    match verb.as_str() {
        "plan" => plan(&f),
        "check" => check(&f),
        "check-program" => check_program(&f),
        other => Err(Failure::Usage(format!("unknown install command {other:?}"))),
    }
}

fn plan(f: &Flags) -> Result<(), Failure> {
    let (ccsd_args, ctl_args) = (f.words("--ccsd-arg")?, f.words("--ctl-arg")?);
    let programs = PlanPrograms {
        ccsd: Path::new(f.get("--ccsd").unwrap_or("/usr/libexec/ccsd/ccsd")),
        ccsd_args: &ccsd_args,
        shipper: f.not_empty("--audit-shipper-bin")?.map(Path::new),
        ctl: f.not_empty("--ctl")?.unwrap_or("ccsd-ctl"),
        ctl_args: &ctl_args,
    };
    print!(
        "{}",
        install::plan(
            f.need("--core-user")?,
            f.need("--service-user")?,
            Path::new(f.need("--store-dir")?),
            Path::new(f.need("--socket")?),
            &programs,
        )
    );
    Ok(())
}

fn check(f: &Flags) -> Result<(), Failure> {
    let service_uid: u32 = f
        .need("--service-uid")?
        .parse()
        .map_err(|_| Failure::Usage("--service-uid must be a number".into()))?;
    let spec = Spec {
        core_uid: RealFacts.euid(),
        service_uid,
        store_dir: PathBuf::from(f.need("--store-dir")?),
        socket: std::path::absolute(f.need("--socket")?)
            .map_err(|e| Failure::Usage(e.to_string()))?,
        // The audit shipper ccsd runs: named, or next to this program.
        programs: f
            .get("--audit-shipper-bin")
            .map(PathBuf::from)
            .or_else(|| sibling_path(SHIPPER_PROGRAM))
            .into_iter()
            .collect(),
    };
    let mut roles = Vec::new();
    for flag in ROLE_FLAGS {
        roles.extend(f.not_empty(flag)?.map(PathBuf::from));
    }
    // ccsd makes itself non-dumpable at hardened start, so check that state.
    install::make_non_dumpable();
    let mut o = install::check(&spec, &RealFacts);
    // Each distinct program is inspected once.
    let mut seen = spec.programs;
    seen.extend(RealFacts.exe_path());
    for p in roles {
        if !seen.contains(&p) {
            install::also_check_program(&mut o, &RealFacts, &p);
            seen.push(p);
        }
    }
    print!("{}", install::report(&o));
    let n = o.iter().filter(|c| c.failed.is_some()).count();
    if n == 0 {
        Ok(())
    } else {
        Err(Failure::Controls(format!(
            "install check: {n} control(s) failed"
        )))
    }
}

fn check_program(f: &Flags) -> Result<(), Failure> {
    // A misspelled flag must not check this program in place of the one meant.
    if let Some((k, _)) = f.0.iter().find(|(k, _)| k != "--program") {
        return Err(Failure::Usage(format!(
            "install check-program does not take {k}"
        )));
    }
    let program = match f.not_empty("--program")? {
        Some(p) => PathBuf::from(p),
        None => RealFacts.exe_path().ok_or_else(|| {
            Failure::Controls("install check-program: cannot find this program's path".into())
        })?,
    };
    let o = install::check_program(&RealFacts, &program);
    let failed = o.failed.is_some();
    print!("{}", install::report(&[o]));
    if failed {
        return Err(Failure::Controls(
            "install check-program: the control failed".into(),
        ));
    }
    Ok(())
}
