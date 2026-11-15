//! A fixture admission server for ADR 0003 (feature
//! `ccsd-m5-identity-gateway-failure-tests`). Test-only: built with the
//! `test-fixture-identity-gateway` feature, never shipped.
//!
//! It stands in for core's accept loop with the gateway sockets and the guard
//! socket, and for the SPIFFE Workload API with a file. Each gateway socket
//! stands for one gateway identity: the filesystem permission that only that
//! gateway can connect is the stand-in for kernel peer credentials, and with one
//! UID that separation is by path only.
//!
//! Protocol, one line each way. On connect the server sends `CONN <id>`. A
//! client sends `ENV <spiffe_id> <trust_domain> <fingerprint> <not_after>
//! <connection_id> <request_id>` and gets `ADMIT` or `REFUSE <code>`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ccsd_core::identity_gateway::{
    status_line, Conn, Envelope, FileSvidSource, GatewayConfig, Verifier,
};

type Shared = Arc<Mutex<Verifier<FileSvidSource>>>;

fn serve(stream: UnixStream, conn: Conn, config: PathBuf, v: Shared) {
    let mut out = match stream.try_clone() {
        Ok(o) => o,
        Err(_) => return,
    };
    if writeln!(out, "CONN {}", conn.id).is_err() {
        return;
    }
    for line in BufReader::new(stream).lines().map_while(Result::ok) {
        let p: Vec<&str> = line.split_whitespace().collect();
        let env = match p.as_slice() {
            ["ENV", id, td, fp, na, cid, rid] => (|| {
                Some(Envelope {
                    spiffe_id: id.to_string(),
                    trust_domain: td.to_string(),
                    fingerprint: fp.to_string(),
                    not_after: na.parse().ok()?,
                    connection_id: cid.parse().ok()?,
                    request_id: rid.parse().ok()?,
                })
            })(),
            _ => None,
        };
        let reply = match env {
            None => "REFUSE malformed".to_string(),
            // The trust list is read again for every request.
            Some(env) => match GatewayConfig::load(&config) {
                Err(_) => "REFUSE remote_identity_disabled".to_string(),
                Ok(cfg) => match v.lock().unwrap().admit(&cfg, &conn, &env) {
                    Ok(()) => "ADMIT".to_string(),
                    Err(r) => format!("REFUSE {r}"),
                },
            },
        };
        if writeln!(out, "{reply}").is_err() {
            return;
        }
    }
}

fn listen(path: String, gateway: Option<String>, config: PathBuf, v: Shared, next: Arc<AtomicU64>) {
    let l = UnixListener::bind(&path).unwrap_or_else(|e| {
        eprintln!("ccsd-idgw-fixture: cannot bind {path}: {e}");
        std::process::exit(2)
    });
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let conn = Conn {
                id: next.fetch_add(1, Ordering::SeqCst),
                gateway: gateway.clone(),
            };
            let (c, v) = (config.clone(), Arc::clone(&v));
            std::thread::spawn(move || serve(s, conn, c, v));
        }
    });
}

fn main() -> ExitCode {
    let (mut config, mut source) = (None, None);
    let (mut gateways, mut guard) = (Vec::new(), None);
    let mut defeat = false;
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        if f == "--test-defeat-gateway-binding" {
            defeat = cfg!(feature = "test-defeat-gateway-binding");
            continue;
        }
        let v = a.next();
        match (f.as_str(), v) {
            ("--config", Some(v)) => config = Some(PathBuf::from(v)),
            ("--source", Some(v)) => source = Some(PathBuf::from(v)),
            ("--guard-socket", Some(v)) => guard = Some(v),
            ("--gateway-socket", Some(v)) => match v.split_once('=') {
                Some((id, path)) => gateways.push((id.to_string(), path.to_string())),
                None => return ExitCode::from(2),
            },
            _ => {
                eprintln!("ccsd-idgw-fixture: bad argument {f}");
                return ExitCode::from(2);
            }
        }
    }
    let (Some(config), Some(source)) = (config, source) else {
        return ExitCode::from(2);
    };
    eprintln!(
        "ccsd-idgw-fixture: {}",
        status_line(Some(&GatewayConfig::load(&config)))
    );
    #[allow(unused_mut)]
    let mut verifier = Verifier::new(FileSvidSource::new(source));
    #[cfg(feature = "test-defeat-gateway-binding")]
    {
        verifier.defeat_binding = defeat;
    }
    let _ = defeat;
    let v: Shared = Arc::new(Mutex::new(verifier));
    let next = Arc::new(AtomicU64::new(1));
    for (id, path) in gateways {
        listen(
            path,
            Some(id),
            config.clone(),
            Arc::clone(&v),
            Arc::clone(&next),
        );
    }
    if let Some(g) = guard {
        listen(g, None, config.clone(), Arc::clone(&v), Arc::clone(&next));
    }
    eprintln!("ccsd-idgw-fixture: ready");
    loop {
        std::thread::park();
    }
}
