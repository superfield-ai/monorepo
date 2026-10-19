//! `forge-rust-hygiene [--manifest-path <Cargo.toml>] [--target-dir <dir>] [--json]`
//!
//! Builds the workspace (debug, offline-capable once fetched) to learn how
//! many bytes each package puts in `target/`, then reports, ranked by bytes,
//! the duplicate versions, default features and possibly unused dependencies
//! that cost the most. Nothing is changed.

use forge_rust_hygiene::{analyse, render_text, Options};
use std::path::PathBuf;

fn main() {
    let mut manifest = PathBuf::from("Cargo.toml");
    let mut target_dir: Option<PathBuf> = None;
    let mut json = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--manifest-path" => manifest = args.next().map(PathBuf::from).unwrap_or(manifest),
            "--target-dir" => target_dir = args.next().map(PathBuf::from),
            "--json" => json = true,
            "-h" | "--help" => {
                println!(
                    "usage: forge-rust-hygiene [--manifest-path Cargo.toml] [--target-dir DIR] [--json]\n\n\
                     Reports, ranked by the bytes each costs in a debug build, the dependencies\n\
                     that appear in more than one version, the default features that pull in\n\
                     extra crates, and the dependencies no source file mentions. Changes nothing."
                );
                return;
            }
            other => {
                eprintln!("forge-rust-hygiene: unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    match analyse(&Options {
        manifest,
        target_dir,
    }) {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                print!("{}", render_text(&report));
            }
        }
        Err(e) => {
            eprintln!("forge-rust-hygiene: {e}");
            std::process::exit(1);
        }
    }
}
