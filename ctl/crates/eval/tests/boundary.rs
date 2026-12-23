//! The evaluation crate has no network and no model-client dependency, and
//! contains no tool that is not Rust.
//!
//! The direct-dependency list is an allowlist, the full `cargo tree` is
//! screened against named network, model-client and workspace crates, the
//! shipped source is screened for network use, and the crate directory is
//! screened for shell scripts, Python and other languages. `--offline`: the
//! tree comes from the lockfile already there.

use std::path::{Path, PathBuf};
use std::process::Command;

const ALLOWED_DIRECT: &[&str] = &["serde", "serde_json"];

const FORBIDDEN: &[&str] = &[
    // network clients and servers
    "reqwest",
    "hyper",
    "hyper-util",
    "tonic",
    "ureq",
    "surf",
    "isahc",
    "attohttpc",
    "curl",
    "tokio",
    "async-std",
    "mio",
    "socket2",
    "rustls",
    "native-tls",
    "openssl",
    "h2",
    "http",
    // model clients
    "anthropic",
    "async-openai",
    "openai",
    "genai",
    "rig-core",
    "ollama-rs",
    "llm",
    "misanthropy",
    // workspace crates that own a process, a vendor call or a socket
    "forge-core",
    "forge-flow",
    "forge-git",
    "forge-ci",
    "forge-workflow",
    "forge-agent",
    "forge-sandbox",
    "forge-flowd",
    "forge-flowd-protocol",
    "forge-flowd-client",
    "forge-flowd-authority",
    "forgectl",
    "workctl",
];

fn tree(extra: &[&str]) -> Vec<String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .args([
            "tree",
            "--offline",
            "--package",
            "forge-eval",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .args(extra)
        .output()
        .expect("cargo tree should run");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .lines()
        .map(|l| l.split_whitespace().next().unwrap_or("").to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

#[test]
fn only_allowlisted_direct_dependencies() {
    let mut direct: Vec<String> = tree(&["--depth", "1"]).into_iter().skip(1).collect();
    direct.sort();
    direct.dedup();
    assert!(!direct.is_empty(), "cargo tree listed no dependencies");
    let extra: Vec<&String> = direct
        .iter()
        .filter(|d| !ALLOWED_DIRECT.contains(&d.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "forge-eval gained a dependency outside the allowlist: {extra:?}"
    );
}

#[test]
fn no_network_or_model_client_crate_anywhere_in_the_tree() {
    let all = tree(&[]);
    assert_eq!(all.first().map(String::as_str), Some("forge-eval"));
    let hits: Vec<&String> = all
        .iter()
        .skip(1)
        .filter(|n| FORBIDDEN.contains(&n.as_str()))
        .collect();
    assert!(
        hits.is_empty(),
        "forge-eval depends on forbidden crates: {hits:?}"
    );
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn no_network_use_and_no_process_spawn_in_the_shipped_source() {
    let mut files = Vec::new();
    walk(
        &Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read");
        for needle in [
            "std::net",
            "std::process",
            "TcpStream",
            "UdpSocket",
            "http://",
            "https://",
        ] {
            assert!(
                !text.contains(needle),
                "{} mentions {needle}",
                file.display()
            );
        }
    }
}

#[test]
fn the_crate_holds_rust_and_data_only() {
    let mut files = Vec::new();
    walk(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()),
        &mut files,
    );
    for f in files {
        let ext = f.extension().and_then(|e| e.to_str()).unwrap_or("");
        assert!(
            matches!(ext, "rs" | "toml" | "json" | "jsonl" | "md"),
            "{} is not Rust or plain data: no scripts or other languages in this crate",
            f.display()
        );
    }
}

#[test]
fn every_source_file_stays_under_the_navigation_ceiling() {
    let mut files = Vec::new();
    walk(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()),
        &mut files,
    );
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "rs"))
    {
        let lines = std::fs::read_to_string(f).unwrap().lines().count();
        assert!(lines < 2000, "{} has {lines} lines", f.display());
    }
}
