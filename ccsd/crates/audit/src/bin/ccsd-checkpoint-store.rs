//! The external checkpoint store process (ADR 0031):
//! `ccsd-checkpoint-store --sink SOCKET --head-dir DIR --seed-file F --socket PATH`.
//! It reads and writes the audit sink through its socket only, holds its own
//! Ed25519 checkpoint seed from F (0600) and the live head in DIR (0700), and
//! serves core's publish and newest requests on a 0600 socket. It prints
//! `ready` and its public key as `key HEX64`.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use ccsd_audit::checkpoint_service::CheckpointService;
use ccsd_audit::sink::{hex, unhex, RemoteSink};
use ccsd_core::checkpoint::CheckpointSigner;

fn main() {
    let mut m = std::collections::HashMap::new();
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        m.insert(f, a.next().unwrap_or_default());
    }
    let get = |k: &str| {
        m.get(k).cloned().unwrap_or_else(|| {
            eprintln!(
                "usage: ccsd-checkpoint-store --sink SOCKET --head-dir DIR --seed-file F --socket PATH"
            );
            std::process::exit(2)
        })
    };
    let seed_text = std::fs::read_to_string(get("--seed-file")).expect("seed");
    let seed: [u8; 32] = unhex(seed_text.trim())
        .and_then(|b| b.try_into().ok())
        .expect("seed must be 64 hex digits");
    let signer = CheckpointSigner::from_seed(&seed).expect("seed");
    println!("key {}", hex(&signer.public_key()));
    let svc = CheckpointService::new(
        Box::new(RemoteSink::new(&PathBuf::from(get("--sink")))),
        signer,
        &PathBuf::from(get("--head-dir")),
    )
    .expect("head directory");
    let socket = get("--socket");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    println!("ready");
    let _ = svc.serve(&listener);
}
