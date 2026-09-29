//! `melt` command line. Today: `melt new` and `melt check`.

mod ledger;
mod new;

use ledger::{counts, parse, problems, Status};
use std::path::Path;
use std::process::ExitCode;

const LEDGER: &str = "docs/blueprint/conformance.yaml";

fn check(root: &Path, strict: bool) -> Result<bool, String> {
    let path = root.join(LEDGER);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let entries = parse(&text).map_err(|e| format!("{LEDGER}:{}: {}", e.line, e.message))?;

    let mut ok = true;
    for p in problems(&entries) {
        eprintln!("error: {p}");
        ok = false;
    }

    println!("{} rules", entries.len());
    for (status, n) in counts(&entries) {
        println!("  {:<10} {n}", status.name());
    }
    let pending = entries
        .iter()
        .filter(|e| e.status == Status::Pending)
        .count();
    if pending > 0 && strict {
        eprintln!("error: {pending} rules are still pending");
        ok = false;
    }
    Ok(ok)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") => {
            let strict = args.iter().any(|a| a == "--strict");
            match check(Path::new("."), strict) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(m) => {
                    eprintln!("error: {m}");
                    ExitCode::from(2)
                }
            }
        }
        Some("new") => match args.get(1) {
            Some(name) if new::valid_name(name) => match new::generate(Path::new(name), name) {
                Ok(()) => {
                    println!("created {name}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(2)
                }
            },
            _ => {
                eprintln!("error: name must be lowercase letters, digits, and dashes, starting with a letter");
                ExitCode::from(2)
            }
        },
        _ => {
            eprintln!("usage: melt new <name> | melt check [--strict]");
            ExitCode::from(2)
        }
    }
}
