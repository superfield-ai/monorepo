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
//! height (ADR 0010, ADR 0023). `--state-dir D` (a 0700 directory of the
//! verifier's own, required with `--alarm-file`) holds the frozen heights in
//! `frozen-heights`, so a restarted verifier alarms for records an old
//! incarnation retained while it was down. `--init-frozen-heights 1` creates
//! the empty file on a first start. A missing or damaged file makes the
//! verifier refuse every receipt and name the file.
//! The test-only `--test-skip-scan` runs the timer and never scans, and
//! `--test-reset-heights` empties the persisted heights at start.
//!
//! In both modes the process at `--sink` must run as `--sink-uid N` (default:
//! the verifier's own UID). The kernel's answer is checked before a byte is
//! sent, so a process that bound the sink path first cannot serve records the
//! sink never kept (review finding R4). With `--serve`, `--socket-gid GID`
//! opens the socket 0660 to that group (ADR 0038), and `--allow-uid U1,U2`
//! names the peers answered (default: the verifier's own UID). The test-only
//! `--test-skip-sink-peer-check 1` skips the sink check (the defeat run).
//! The test-only `--test-incarnation-by-name` counts any stream id the sink
//! holds as proof of its incarnation, the rule before review finding R1.

use std::path::PathBuf;

use ccsd_audit::alarm_watch::AlarmWatch;
use ccsd_audit::frozen_store::FrozenStore;
use ccsd_audit::sink::{unhex, RemoteSink, StreamId};
use ccsd_audit::verifier::Verifier;
use ccsd_audit::verifier_server::{KeySource, VerifierServer};
use ccsd_core::receipt::ReceiptIssuer;

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s)
        .and_then(|v| v.try_into().ok())
        .expect("bad hex length")
}

/// The sink client: the peer at `--sink` must run as `--sink-uid`.
fn remote_sink(m: &std::collections::HashMap<String, String>) -> RemoteSink {
    let path = m.get("--sink").unwrap_or_else(|| panic!("missing --sink"));
    #[allow(unused_mut)]
    let mut r = RemoteSink::new(&PathBuf::from(path));
    if let Some(uid) = m.get("--sink-uid") {
        r = r.with_sink_uid(uid.parse().unwrap_or_else(|_| {
            eprintln!("--sink-uid needs a UID");
            std::process::exit(2)
        }));
    }
    #[cfg(feature = "test-defeat-sink-peer-check")]
    {
        r.skip_peer_check = m.contains_key("--test-skip-sink-peer-check");
    }
    r
}

fn serve(m: &std::collections::HashMap<String, String>, socket: &str) {
    let get = |k: &str| m.get(k).cloned().unwrap_or_else(|| panic!("missing {k}"));
    let seed_text =
        ccsd_core::artifacts::read_secret_file(std::path::Path::new(&get("--seed-file")))
            .unwrap_or_else(|e| {
                eprintln!("seed file refused: {e}");
                std::process::exit(2)
            });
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
    let mut v = Verifier::new(Box::new(remote_sink(m)), [0; 65], [0; 32], issuer);
    // The heights file is opened here and read again before every receipt.
    // A bad directory stops the process. A bad file refuses receipts.
    let state = m.get("--alarm-file").map(|_| {
        let dir = PathBuf::from(get("--state-dir"));
        let init = m.contains_key("--init-frozen-heights");
        let store = FrozenStore::open(&dir, init).unwrap_or_else(|e| panic!("{e}"));
        #[cfg(feature = "test-reset-heights")]
        if m.contains_key("--test-reset-heights") {
            store.test_reset().unwrap_or_else(|e| panic!("{e}"));
        }
        dir
    });
    if let Some(dir) = &state {
        v = v.with_frozen_store(FrozenStore::open(dir, false).expect("state dir"));
    }
    if let Some(file) = m.get("--alarm-file") {
        let every = std::time::Duration::from_millis(
            m.get("--scan-interval-ms")
                .map_or(1000, |v| v.parse().expect("scan interval")),
        );
        let sink = remote_sink(m);
        let file = PathBuf::from(file);
        let dir = state.clone().expect("state dir");
        let seed = arr::<32>(seed_text.trim());
        let key_id = arr(&get("--key-id"));
        let skip = cfg!(feature = "test-skip-scan") && m.contains_key("--test-skip-scan");
        let by_name = m.contains_key("--test-incarnation-by-name");
        // The alarm thread reads the same key source as the receipt path.
        let alarm_keys = keys.clone();
        // The verifier is built in the thread: its sink handle is not Send.
        std::thread::spawn(move || {
            let issuer = ReceiptIssuer::from_seed(&seed, key_id).expect("seed");
            let store = FrozenStore::open(&dir, false).expect("state dir");
            #[allow(unused_mut)]
            let mut v =
                Verifier::new(Box::new(sink), [0; 65], [0; 32], issuer).with_frozen_store(store);
            #[cfg(feature = "test-defeat-incarnation-by-name")]
            {
                v.incarnation_by_name = by_name;
            }
            let _ = by_name;
            let mut watch = AlarmWatch::new(v, &file)
                .expect("alarm file")
                .with_keys(alarm_keys);
            loop {
                watch.tick(skip);
                std::thread::sleep(every);
            }
        });
    }
    #[cfg(feature = "test-defeat-incarnation-by-name")]
    {
        v.incarnation_by_name = m.contains_key("--test-incarnation-by-name");
    }
    let gid: Option<u32> = m.get("--socket-gid").map(|g| {
        g.parse().unwrap_or_else(|_| {
            eprintln!("--socket-gid needs a GID");
            std::process::exit(2)
        })
    });
    let mut server = VerifierServer::new(v, Some(keys));
    if let Some(list) = m.get("--allow-uid") {
        let uids: Result<Vec<u32>, _> = list.split(',').map(str::parse).collect();
        match uids {
            Ok(u) if !u.is_empty() => server = server.with_allowed_uids(u),
            _ => {
                eprintln!("--allow-uid needs a comma-separated list of UIDs");
                std::process::exit(2)
            }
        }
    }
    // 0600 by default. With --socket-gid the group may connect (mode 0660),
    // set before the socket reaches its path. The UID list decides who is
    // answered. Only a dead socket at the path is replaced (finding I5).
    let listener = ccsd_peercred::bind_private_group(std::path::Path::new(socket), gid)
        .unwrap_or_else(|e| {
            let group = gid.map_or_else(String::new, |g| format!(" for --socket-gid {g}"));
            eprintln!("bind {socket}{group}: {e}");
            std::process::exit(2)
        });
    println!("ready");
    let _ = server.serve(&listener);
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
        Box::new(remote_sink(&m)),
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
