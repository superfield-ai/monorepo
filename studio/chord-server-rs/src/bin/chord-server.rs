//! chord-server-rs standalone launcher: `cargo run -p chord-server-rs --bin
//! chord-server`. Mirrors the boot env-var contract used by the reference
//! TypeScript servers' own standalone launchers:
//!
//!   PORT     — TCP port to bind (default 4174; 0 => OS-assigned ephemeral).
//!   SF_HOST  — bind host (default 127.0.0.1).
//!   SF_PROJECT — active project dir (default: the flagship Markdown editor,
//!                `examples/markdown-editor`, relative to the repo root).
//!   CHORD_JOIN_TICKET_KEY_FILE — a file holding the key join tickets are
//!                verified with (at least 32 bytes; surrounding whitespace is
//!                trimmed). A join binds the role its ticket carries. Unset,
//!                every join is refused and only `/healthz`, `/chord/*` and
//!                `/chord/validate` serve (chord/frames.md §4.1.1).
//!
//! On successful bind, prints ONE machine-readable JSON line to stdout —
//! `{"url":"...","port":...}` — before any other output, so a test/CI
//! harness can capture the actual (possibly OS-assigned) port without
//! scraping prose. Human-readable status goes to stderr.

use std::path::{Path, PathBuf};

use chord_server_rs::pin::verify_contract_pin;
use chord_server_rs::server::{serve, BuildOpts};
use chord_server_rs::ticket::JoinTicketKey;
use serde_json::Value;

fn repo_root() -> PathBuf {
    // chord-server-rs/Cargo.toml's directory is CARGO_MANIFEST_DIR; the repo
    // root is its parent (chord-server-rs must live directly under it, same
    // convention as tests/conformance_verdict.rs).
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("chord-server-rs must live directly under the repo root")
        .to_path_buf()
}

fn read_json(path: &Path) -> Value {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

#[tokio::main]
async fn main() {
    let root = repo_root();
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4174);
    let host = std::env::var("SF_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let project_dir = std::env::var("SF_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("examples").join("markdown-editor"));

    let chord_dir = root.join("chord");
    // Serve only the pinned runtimeVersion 1 contract. A drifted chord/
    // directory stops the boot with the reason.
    if let Err(err) = verify_contract_pin(&chord_dir) {
        panic!("chord/ does not match its runtimeVersion 1 pin: {err}");
    }
    let schema_json = read_json(&chord_dir.join("schema.json"));
    let capabilities_json = read_json(&chord_dir.join("capabilities.json"));

    let fixtures_dir = project_dir.join("tests").join("fixtures");
    let base_spec = read_json(&fixtures_dir.join("baseline.json"));
    let doc_seed = read_json(&fixtures_dir.join("seed.json"));

    let join_ticket_key = std::env::var("CHORD_JOIN_TICKET_KEY_FILE")
        .ok()
        .map(|path| {
            let raw = std::fs::read_to_string(&path).unwrap_or_else(|err| {
                panic!("failed to read CHORD_JOIN_TICKET_KEY_FILE {path}: {err}")
            });
            JoinTicketKey::new(raw.trim().as_bytes())
                .unwrap_or_else(|err| panic!("CHORD_JOIN_TICKET_KEY_FILE {path}: {err}"))
        });
    if join_ticket_key.is_none() {
        eprintln!("[chord-server-rs] CHORD_JOIN_TICKET_KEY_FILE is unset: every join is refused");
    }
    // Origins besides its own that may open `/ws` (comma separated). Unset refuses every cross-origin upgrade.
    let allowed_origins: Vec<String> = std::env::var("CHORD_ALLOWED_ORIGINS")
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let opts = BuildOpts {
        join_ticket_key,
        base_spec,
        doc_seed,
        fixtures_dir: Some(fixtures_dir),
        chord_dir,
        schema_json,
        capabilities_json,
        allowed_origins,
    };

    let (addr, fut) = serve(&host, port, opts)
        .await
        .unwrap_or_else(|err| panic!("failed to bind {host}:{port}: {err}"));

    let url = format!("http://{addr}");
    // Machine-readable boot line — MUST be the first stdout line and MUST be
    // valid JSON so a spawning test/CI harness can capture the actual port.
    println!("{}", serde_json::json!({ "url": url, "port": addr.port() }));
    eprintln!("[chord-server-rs] listening at {url} (ws: {url}/ws)");

    fut.await;
}
