//! The verifier process:
//! `ccsd-audit-verifier --sink SOCKET --seed-file F --key-id HEX16 --audit-key HEX130
//!  --stream STORE16:INC:EPOCH --sequence N --hash HEX64 --now SECS`.
//! It reads the sink through the socket only, holds its own Ed25519 seed from
//! F (kept 0600 in a directory the sink process cannot enter in a two-account
//! deployment), and prints the signed receipt as `HEX(bytes) HEX(signature)`
//! when it confirmed the record. Otherwise it prints the refusal and exits 1.

use std::path::PathBuf;

use ccsd_audit::sink::{unhex, RemoteSink, StreamId};
use ccsd_audit::verifier::Verifier;
use ccsd_core::receipt::ReceiptIssuer;

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s)
        .and_then(|v| v.try_into().ok())
        .expect("bad hex length")
}

fn main() {
    let mut m = std::collections::HashMap::new();
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        m.insert(f, a.next().unwrap_or_default());
    }
    let get = |k: &str| m.get(k).cloned().unwrap_or_else(|| panic!("missing {k}"));
    let seed_text = std::fs::read_to_string(PathBuf::from(get("--seed-file"))).expect("seed");
    let issuer = ReceiptIssuer::from_seed(&arr::<32>(seed_text.trim()), arr(&get("--key-id")))
        .expect("seed");
    let st = get("--stream");
    let p: Vec<&str> = st.split(':').collect();
    let stream = StreamId {
        store_id: arr(p[0]),
        incarnation: p[1].parse().expect("incarnation"),
        epoch: p[2].parse().expect("epoch"),
    };
    let mut v = Verifier::new(
        Box::new(RemoteSink::new(&PathBuf::from(get("--sink")))),
        arr(&get("--audit-key")),
        [0; 32],
        issuer,
    );
    let seq = get("--sequence").parse().expect("sequence");
    let now = get("--now").parse().expect("now");
    match v.request_receipt(stream, seq, arr(&get("--hash")), now) {
        Ok(r) => {
            println!(
                "{} {}",
                ccsd_audit::sink::hex(&r.bytes),
                ccsd_audit::sink::hex(&r.signature)
            );
        }
        Err(e) => {
            println!("refused {e:?}");
            std::process::exit(1);
        }
    }
}
