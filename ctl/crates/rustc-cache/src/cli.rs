//! The subcommands a job runner or a hosted forge calls on a store. They run
//! outside every job (docs/technical/rustc-cache.md, "Freed by reference").
//!
//! ```text
//! forge-rustc-cache record-uses --store S --job-store DIR --commit COMMIT
//! forge-rustc-cache free        --store S --trunk COMMIT [--ticket C]... [--candidate C]... [--never-built C]...
//! ```
//!
//! Each prints one JSON line and exits 0, or names its refusal on stderr and
//! exits 3. A malformed command line exits 2.

use std::ffi::OsString;
use std::path::PathBuf;

use serde_json::json;

use crate::live_refs::{free_by_reference, LiveCommits};
use crate::uses;

const COMMANDS: [&str; 2] = ["record-uses", "free"];

struct Flags(Vec<(String, OsString)>);

impl Flags {
    fn parse(args: &[OsString], known: &[&str]) -> Result<Flags, String> {
        let mut out = Vec::new();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let name = a.to_str().filter(|a| known.contains(a)).ok_or_else(|| {
                format!("unexpected argument {a:?}; expected {}", known.join(" "))
            })?;
            let value = it.next().ok_or_else(|| format!("{name} needs a value"))?;
            out.push((name.to_string(), value.clone()));
        }
        Ok(Flags(out))
    }

    fn all(&self, name: &str) -> impl Iterator<Item = &OsString> + '_ {
        let name = name.to_string();
        self.0
            .iter()
            .filter(move |(n, _)| *n == name)
            .map(|(_, v)| v)
    }

    fn one(&self, name: &str) -> Result<&OsString, String> {
        let mut values = self.all(name);
        match (values.next(), values.next()) {
            (Some(v), None) => Ok(v),
            _ => Err(format!("{name} is needed exactly once")),
        }
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        self.one(name).map(PathBuf::from)
    }

    fn text(&self, name: &str) -> Result<String, String> {
        text(self.one(name)?)
    }

    fn texts<C: FromIterator<String>>(&self, name: &str) -> Result<C, String> {
        self.all(name).map(text).collect()
    }
}

fn text(v: &OsString) -> Result<String, String> {
    v.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{v:?} is not UTF-8"))
}

enum Failure {
    Usage(String),
    Refused(String),
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Failure::Usage(why)
    }
}

fn refused(e: impl std::fmt::Display) -> Failure {
    Failure::Refused(e.to_string())
}

fn dispatch(command: &str, args: &[OsString]) -> Result<serde_json::Value, Failure> {
    match command {
        "record-uses" => {
            let f = Flags::parse(args, &["--store", "--job-store", "--commit"])?;
            let n = uses::record_job(
                &f.path("--store")?,
                &f.path("--job-store")?,
                &f.text("--commit")?,
            )
            .map_err(refused)?;
            Ok(json!({ "recorded": n }))
        }
        _ => {
            let f = Flags::parse(
                args,
                &[
                    "--store",
                    "--trunk",
                    "--ticket",
                    "--candidate",
                    "--never-built",
                ],
            )?;
            let live = LiveCommits {
                trunk: f.text("--trunk")?,
                open_tickets: f.texts("--ticket")?,
                queued_candidates: f.texts("--candidate")?,
                never_built: f.texts("--never-built")?,
            };
            let r = free_by_reference(&f.path("--store")?, &live).map_err(refused)?;
            Ok(json!({
                "freed": r.freed, "freed_bytes": r.freed_bytes,
                "live": r.live, "unknown": r.unknown,
            }))
        }
    }
}

/// Run a subcommand and return its exit code, or `None` when `args` is not
/// one. Cargo's first argument is the path of a rustc, never one of these.
pub fn run(args: &[OsString]) -> Option<i32> {
    let (command, rest) = args.split_first()?;
    let command = command.to_str().filter(|c| COMMANDS.contains(c))?;
    Some(match dispatch(command, rest) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(Failure::Usage(why)) => {
            eprintln!("forge-rustc-cache {command}: {why}");
            2
        }
        Err(Failure::Refused(why)) => {
            eprintln!("forge-rustc-cache {command}: refused: {why}");
            3
        }
    })
}
