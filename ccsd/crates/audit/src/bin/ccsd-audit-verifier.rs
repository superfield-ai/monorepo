//! The verifier process:
//! `ccsd-audit-verifier --sink SOCKET --seed-file F --key-id HEX16 --audit-key HEX130
//!  --stream STORE16:INC:EPOCH --sequence N --hash HEX64 --now SECS`.
//! It reads the sink through the socket only, holds its own Ed25519 seed from
//! F (kept 0600 in a directory the sink process cannot enter in a two-account
//! deployment), and prints the signed receipt as `HEX(bytes) HEX(signature)`
//! when it confirmed the record. Otherwise it prints the refusal and exits 1.
//!
//! With `--serve SOCKET` (and `--audit-key-file F` in place of `--audit-key`) it
//! instead serves the shipper's receipt requests on a 0600 socket until killed,
//! and prints `ready` (ADR 0024). The audit keys come from core's socket
//! (`--core-socket PATH --core-uid N`, ADR 0032: the verifier checks the
//! kernel's answer for who runs core and asks for every epoch's key), or from
//! `--audit-key-file`, read before every request.
//!
//! With `--serve` and `--alarm-file F` (in the verifier's own directory) it also
//! runs `Verifier::scan` every `--scan-interval-ms` (default 1000) and writes
//! each `OldIncarnationAdvanced` alarm to stderr and to F (0600), once per new
//! height (ADR 0010, ADR 0023). The frozen heights are in memory only: a
//! restarted verifier freezes each old stream at the height it first sees, so
//! records an old incarnation retained while no verifier ran raise no alarm.
//! The test-only `--test-skip-scan` runs the timer and never scans.

use std::path::PathBuf;

use ccsd_audit::alarm_watch::AlarmWatch;
use ccsd_audit::sink::{unhex, RemoteSink, StreamId};
use ccsd_audit::verifier::Verifier;
use ccsd_audit::verifier_server::{KeySource, VerifierServer};
use ccsd_core::receipt::ReceiptIssuer;

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s)
        .and_then(|v| v.try_into().ok())
        .expect("bad hex length")
}

fn serve(m: &std::collections::HashMap<String, String>, socket: &str) {
    use std::os::unix::fs::PermissionsExt;
    let get = |k: &str| m.get(k).cloned().unwrap_or_else(|| panic!("missing {k}"));
    let seed_text = std::fs::read_to_string(get("--seed-file")).expect("seed");
    let issuer = ReceiptIssuer::from_seed(&arr::<32>(seed_text.trim()), arr(&get("--key-id")))
        .expect("seed");
    // The audit keys come from core's socket, whose peer must run as
    // `--core-uid` (ADR 0032), or from a file an operator keeps (ADR 0024).
    let keys = match m.get("--core-socket") {
        Some(sock) => KeySource::Core {
            socket: PathBuf::from(sock),
            core_uid: get("--core-uid").parse().expect("core uid"),
        },
        None => KeySource::File(PathBuf::from(get("--audit-key-file"))),
    };
    let v = Verifier::new(
        Box::new(RemoteSink::new(&PathBuf::from(get("--sink")))),
        [0; 65],
        [0; 32],
        issuer,
    );
    if let Some(file) = m.get("--alarm-file") {
        let every = std::time::Duration::from_millis(
            m.get("--scan-interval-ms")
                .map_or(1000, |v| v.parse().expect("scan interval")),
        );
        let sink = PathBuf::from(get("--sink"));
        let file = PathBuf::from(file);
        let seed = arr::<32>(seed_text.trim());
        let key_id = arr(&get("--key-id"));
        let skip = cfg!(feature = "test-skip-scan") && m.contains_key("--test-skip-scan");
        // The verifier is built in the thread: its sink handle is not Send.
        std::thread::spawn(move || {
            let issuer = ReceiptIssuer::from_seed(&seed, key_id).expect("seed");
            let v = Verifier::new(Box::new(RemoteSink::new(&sink)), [0; 65], [0; 32], issuer);
            let mut watch = AlarmWatch::new(v, &file).expect("alarm file");
            loop {
                watch.tick(skip);
                std::thread::sleep(every);
            }
        });
    }
    let _ = std::fs::remove_file(socket);
    let listener = std::os::unix::net::UnixListener::bind(socket).expect("bind");
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    println!("ready");
    let _ = VerifierServer::new(v, Some(keys)).serve(&listener);
}

fn main() {
    let mut m = std::collections::HashMap::new();
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        m.insert(f, a.next().unwrap_or_default());
    }
    let get = |k: &str| m.get(k).cloned().unwrap_or_else(|| panic!("missing {k}"));
    if let Some(socket) = m.get("--serve") {
        serve(&m, socket);
        return;
    }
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
