//! The verb table and dispatch (`docs/git-backed-design.md` §10).
//!
//! Contract of a verb module: it exports exactly
//! `pub fn command() -> clap::Command` and
//! `pub fn run(matches: &clap::ArgMatches, repo: &gitlib::Repo) -> Result<serde_json::Value, SharpError>`.
//! A module that owns more than one verb in the §10 table (read/tree,
//! dilemma/resolve, clone/fetch/push) adds `<verb>_command` / `<verb>_run`
//! pairs with the same shapes. This file holds only the table, the dispatch,
//! and the exit-code mapping: 0 ok, 2 dilemma or refusal, 3 compare-and-swap
//! lost, 64 not implemented, 1 any other error.
//!
//! Output: one JSON object on stdout on success. On failure one JSON object on
//! stderr: `{"error":{"kind","message"},"exit":<code>}`.

use std::path::Path;

use clap::{Arg, ArgMatches, Command};
use serde_json::Value;

use crate::error::SharpError;
use crate::gitlib::Repo;
use crate::symbol_graph;
#[cfg(feature = "non-selection-verbs")]
use crate::{
    admit, blameverb, changeset, diffverb, dilemma, land, logverb, mono, ops, projection_git,
    readverbs, show, task, transport, watch,
};

type RunFn = fn(&ArgMatches, &Repo) -> Result<Value, SharpError>;

struct Verb {
    name: &'static str,
    command: fn() -> Command,
    run: RunFn,
}

/// Every verb of the §10 table, in table order.
const VERBS: &[Verb] = &[
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "read",
        command: readverbs::command,
        run: readverbs::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "tree",
        command: readverbs::tree_command,
        run: readverbs::tree_run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "show",
        command: show::command,
        run: show::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "log",
        command: logverb::command,
        run: logverb::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "diff",
        command: diffverb::command,
        run: diffverb::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "blame",
        command: blameverb::command,
        run: blameverb::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "write-changeset",
        command: changeset::command,
        run: changeset::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "projection",
        command: projection_git::command,
        run: projection_git::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "dilemma",
        command: dilemma::command,
        run: dilemma::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "resolve",
        command: dilemma::resolve_command,
        run: dilemma::resolve_run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "land",
        command: land::command,
        run: land::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "undo",
        command: ops::command,
        run: ops::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "task",
        command: task::command,
        run: task::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "admit",
        command: admit::command,
        run: admit::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "clone",
        command: transport::command,
        run: transport::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "fetch",
        command: transport::fetch_command,
        run: transport::fetch_run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "push",
        command: transport::push_command,
        run: transport::push_run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "mono",
        command: mono::command,
        run: mono::run,
    },
    #[cfg(feature = "non-selection-verbs")]
    Verb {
        name: "watch",
        command: watch::command,
        run: watch::run,
    },
    Verb {
        name: "symbol-selection",
        command: symbol_graph::command,
        run: symbol_graph::run,
    },
];

/// Verbs that run without an existing repository.
#[cfg(feature = "non-selection-verbs")]
const REPO_FREE: &[&str] = &["clone"];
#[cfg(not(feature = "non-selection-verbs"))]
const REPO_FREE: &[&str] = &[];

fn root_command() -> Command {
    let mut cmd = Command::new("sharp")
        .about("Agent version control on git's formats. One JSON object per verb.")
        .version(env!("CARGO_PKG_VERSION"))
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("repo")
                .long("repo")
                .global(true)
                .value_name("PATH")
                .help("Repository to act on; default: discover from the current directory"),
        );
    for v in VERBS {
        cmd = cmd.subcommand((v.command)());
    }
    cmd
}

fn print_error(e: &SharpError) -> i32 {
    let code = e.exit_code();
    let body = serde_json::json!({
        "error": { "kind": e.kind(), "message": e.to_string() },
        "exit": code,
    });
    eprintln!("{body}");
    code
}

/// Parse the command line, run the verb, print its JSON, and return the exit
/// code. `main.rs` passes it to `std::process::exit`.
pub fn main() -> i32 {
    let matches = match root_command().try_get_matches() {
        Ok(m) => m,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let _ = e.print();
                return 0;
            }
            return print_error(&SharpError::Usage(e.to_string().trim().to_string()));
        }
    };
    let (name, sub) = matches.subcommand().expect("subcommand required");
    let verb = VERBS
        .iter()
        .find(|v| v.name == name)
        .expect("every subcommand is in the table");

    if REPO_FREE.contains(&name) {
        // Transport verbs that create a repository do not open one first.
        #[cfg(feature = "non-selection-verbs")]
        return match transport::clone_run(sub) {
            Ok(value) => {
                println!("{value}");
                0
            }
            Err(e) => print_error(&e),
        };
    }

    let repo = match crate::gitlib::open(matches.get_one::<String>("repo").map(Path::new)) {
        Ok(r) => r,
        Err(e) => return print_error(&e),
    };
    match (verb.run)(sub, &repo) {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(e) => print_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verb_table_matches_command_names() {
        for v in VERBS {
            assert_eq!((v.command)().get_name(), v.name);
        }
        root_command().debug_assert();
    }
}
