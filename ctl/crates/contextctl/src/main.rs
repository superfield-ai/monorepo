use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use contextctl::{assemble, AssembleRequest};
mod cli_channel;

#[derive(Parser)]
#[command(
    name = "contextctl",
    about = "Deterministic context assembly: manifest plus ordered content bundle"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Assemble context from a JSON request. Prints the manifest to stdout.
    Assemble {
        /// Path to an AssembleRequest JSON file.
        #[arg(long)]
        request: PathBuf,
        /// Write the ordered content bundle (JSON) to this file.
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Print only the cache key for a JSON request.
    CacheKey {
        #[arg(long)]
        request: PathBuf,
    },
    /// Print the selection policy version.
    PolicyVersion,
    /// Channels, deliveries, evidence and change notifications over a
    /// namespace store. JSON on stdout (JSONL for streams); a failure is one
    /// JSON object on stderr and a non-zero exit. The authenticated service is
    /// authoritative; this opens the store directly, as the developer profile
    /// does, and refuses while a service holds the namespace.
    Channel(Box<cli_channel::ChannelCommand>),
}

fn load_request(path: &PathBuf) -> Result<AssembleRequest, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Assemble { request, bundle } => {
            let request = load_request(&request)?;
            let assembled = assemble(&request).map_err(|e| e.to_string())?;
            if let Some(path) = bundle {
                std::fs::write(&path, assembled.bundle.to_json_bytes())
                    .map_err(|e| format!("write {}: {e}", path.display()))?;
            }
            print!(
                "{}",
                String::from_utf8_lossy(&assembled.manifest.to_json_bytes())
            );
            Ok(())
        }
        Command::CacheKey { request } => {
            let request = load_request(&request)?;
            let assembled = assemble(&request).map_err(|e| e.to_string())?;
            println!("{}", assembled.manifest.cache_key);
            Ok(())
        }
        Command::PolicyVersion => {
            println!("{}", contextctl::POLICY_VERSION);
            Ok(())
        }
        Command::Channel(cmd) => cli_channel::run(*cmd),
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            // The channel commands report one JSON object; leave it as it is.
            if message.starts_with('{') {
                eprintln!("{message}");
            } else {
                eprintln!("contextctl: {message}");
            }
            ExitCode::FAILURE
        }
    }
}
