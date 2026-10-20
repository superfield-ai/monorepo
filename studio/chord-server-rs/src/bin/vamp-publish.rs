//! vamp-publish: run the Vamp publication checks on one surface and publish
//! it as a project's version-of-record fixture only if every check passes.
//!
//!   cargo run -p chord-server-rs --bin vamp-publish -- \
//!     --project examples/markdown-editor --surface draft.json --name checkpoint-1 --role editor
//!
//! `--project` holds `tests/fixtures/baseline.json` (who may mutate) and
//! `tests/fixtures/seed.json`. `--role` is the role the author publishes with.
//! The checked surface is written to `<project>/tests/fixtures/<name>.json`.
//!
//! Prints the check report as one JSON line on stdout. Exits 0 when the
//! surface is published, 1 when a check blocks it, and 2 on bad input.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chord_server_rs::vamp::{publish, read_json, Contract, PublishError, Surface};
use serde_json::json;

struct Args {
    project: PathBuf,
    surface: PathBuf,
    name: String,
    role: String,
}

fn parse_args() -> Result<Args, String> {
    let mut project = None;
    let mut surface = None;
    let mut name = None;
    let mut role = None;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--project" => project = Some(PathBuf::from(value)),
            "--surface" => surface = Some(PathBuf::from(value)),
            "--name" => name = Some(value),
            "--role" => role = Some(value),
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(Args {
        project: project.ok_or("--project is required")?,
        surface: surface.ok_or("--surface is required")?,
        name: name.ok_or("--name is required")?,
        role: role.ok_or("--role is required")?,
    })
}

fn run() -> Result<ExitCode, String> {
    let args = parse_args()?;
    let chord_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("chord-server-rs must live directly under the studio root")
        .join("chord");
    let contract = Contract::load(&chord_dir)?;
    let fixtures_dir = args.project.join("tests").join("fixtures");
    let spec = read_json(&args.surface)?;
    let base_spec = read_json(&fixtures_dir.join("baseline.json"))?;
    let doc_seed = read_json(&fixtures_dir.join("seed.json"))?;
    let surface = Surface {
        spec: &spec,
        base_spec: &base_spec,
        doc_seed: &doc_seed,
        author_role: &args.role,
    };

    match publish(&contract, &surface, &fixtures_dir, &args.name) {
        Ok((path, report)) => {
            println!("{}", json!({ "published": path, "report": report }));
            Ok(ExitCode::SUCCESS)
        }
        Err(PublishError::Blocked(report)) => {
            println!("{}", json!({ "published": null, "report": report }));
            eprintln!(
                "[vamp-publish] blocked: failing checks {}",
                report.failed_ids().join(", ")
            );
            Ok(ExitCode::from(1))
        }
        Err(err) => Err(err.to_string()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("[vamp-publish] {err}");
            ExitCode::from(2)
        }
    }
}
