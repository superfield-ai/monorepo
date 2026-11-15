//! The external checkpoint store process (ADR 0031):
//! `ccsd-checkpoint-store --sink SOCKET --head-dir DIR --seed-file F --socket PATH`.
//! It reads and writes the audit sink through its socket only, holds its own
//! Ed25519 checkpoint seed from F (0600) and the live head in DIR (0700), and
//! serves core's publish and newest requests on a 0600 socket.
//! Authentication: `[--hardened] --core-uid N [--operator-uid N]
//! [--publisher-key HEX64] [--store-id HEX32] [--max-counter-jump N]`. A
//! publish is answered only from the core UID (kernel credentials), and with a
//! pinned key only when signed by it. `--hardened` needs both. It prints
//! `ready` and its public key as `key HEX64`.

use std::path::PathBuf;

use ccsd_audit::checkpoint_service::{CheckpointService, PublisherAuth, DEFAULT_MAX_JUMP};
use ccsd_audit::sink::{hex, unhex, RemoteSink};
use ccsd_core::checkpoint::CheckpointSigner;

fn main() {
    let mut m = std::collections::HashMap::new();
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        if f == "--hardened" {
            m.insert(f, String::new());
            continue;
        }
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
    let seed_text =
        ccsd_core::artifacts::read_secret_file(std::path::Path::new(&get("--seed-file")))
            .unwrap_or_else(|e| {
                eprintln!("seed file refused: {e}");
                std::process::exit(2)
            });
    let seed: [u8; 32] = unhex(seed_text.trim())
        .and_then(|b| b.try_into().ok())
        .expect("seed must be 64 hex digits");
    let signer = CheckpointSigner::from_seed(&seed).expect("seed");
    println!("key {}", hex(&signer.public_key()));
    #[cfg_attr(not(feature = "test-defeat-checkpoint-head"), allow(unused_mut))]
    let mut svc = CheckpointService::new(
        Box::new(RemoteSink::new(&PathBuf::from(get("--sink")))),
        signer,
        &PathBuf::from(get("--head-dir")),
    )
    .expect("head directory");
    // Test-only (feature `test-defeat-checkpoint-head`): the live head is not
    // compared, the defeat run of `ccsd/crates/core/tests/freshness_restore_process.rs`.
    #[cfg(feature = "test-defeat-checkpoint-head")]
    if m.contains_key("--test-defeat-head-check") {
        svc.skip_head_check = true;
    }
    let hardened = m.contains_key("--hardened");
    let uid_flag = |k: &str| -> Option<u32> {
        m.get(k).map(|v| {
            v.parse().unwrap_or_else(|_| {
                eprintln!("{k} must be a number");
                std::process::exit(2)
            })
        })
    };
    let hexn = |k: &str, n: usize| -> Option<Vec<u8>> {
        m.get(k).map(|v| {
            unhex(v).filter(|b| b.len() == n).unwrap_or_else(|| {
                eprintln!("{k} must be {} hex digits", n * 2);
                std::process::exit(2)
            })
        })
    };
    let publisher_key: Option<[u8; 32]> =
        hexn("--publisher-key", 32).map(|b| b.try_into().unwrap());
    let store_id: Option<[u8; 16]> = hexn("--store-id", 16).map(|b| b.try_into().unwrap());
    match uid_flag("--core-uid") {
        Some(core_uid) => {
            svc = svc.with_auth(PublisherAuth {
                core_uid,
                operator_uid: uid_flag("--operator-uid"),
                publisher_key,
                store_id,
                max_jump: m
                    .get("--max-counter-jump")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_MAX_JUMP),
            });
        }
        None if hardened || publisher_key.is_some() => {
            eprintln!("--hardened and --publisher-key need --core-uid");
            std::process::exit(2);
        }
        None => {}
    }
    // Hardened: a publisher must be authenticated by UID and by signature.
    if hardened && publisher_key.is_none() {
        eprintln!("--hardened needs --core-uid and --publisher-key");
        std::process::exit(2);
    }
    let socket = get("--socket");
    let listener = ccsd_peercred::bind_private(std::path::Path::new(&socket)).expect("bind");
    println!("ready");
    let _ = svc.serve(&listener);
}
