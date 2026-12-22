//! `ccsd-proxy`: the execution proxy as its own process (ADR 0008 broker role,
//! ADR 0009).
//!
//! ```text
//! ccsd-proxy --core-socket PATH --broker-uid UID
//!     --session-id HEX32 --incarnation-id HEX32
//!     --listen IP:PORT --ca-out PEM_FILE --upstream-ca PEM_FILE
//!     --path VAULT_PATH --adapter NAME --auth-header NAME [--auth-prefix TEXT]
//!     --method METHOD ... --allow-destination HOST:PORT ... [--scope SCOPE ...]
//!     [--max-body BYTES] [--read-deadline-ms MS] [--monitor-socket PATH]
//! ```
//!
//! `--monitor-socket` is the path (not a secret) of the Unix stream socket the
//! monitor listens on. The proxy then reports one `ProxyEvent` per request
//! (`crate::proxy_emit`). Emission never blocks or fails a request, and
//! an event it cannot send is counted and reported once the monitor is back.
//!
//! Run it as the broker UID core is configured with for this provider
//! identity. It refuses to start as root or as any other UID. The credential
//! reaches it only from core's reply to `ReleaseToBroker` over `--core-socket`,
//! when a request needs it. It is never an argument, an environment variable
//! or a file, and the process writes nothing but the per-run CA's public
//! certificate to `--ca-out` for the child to trust. Core's own check is the
//! boundary: it reads this process's kernel UID from the socket and refuses the
//! credential to any other UID.
//!
//! The upstream is reached over TLS against only the roots in `--upstream-ca`,
//! after every resolved address is checked public. Network isolation of the
//! child, so that this proxy is its only route out, is an installation step
//! that this binary does not perform (`ccsd/docs/architecture.md`).

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::proxy::{PerRunCa, ProxyConfig, ProxyServer, SecretSource};
use crate::proxy_emit::EventEmitter;
use crate::proxy_events::EventSink;
use ccsd_protocol::request::AdapterSpec;
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str = "usage: ccsd-proxy --core-socket PATH --broker-uid UID \
--session-id HEX32 --incarnation-id HEX32 --listen IP:PORT --ca-out PEM_FILE \
--upstream-ca PEM_FILE --path VAULT_PATH --adapter NAME --auth-header NAME \
[--auth-prefix TEXT] --method METHOD ... --allow-destination HOST:PORT ... \
[--scope SCOPE ...] [--max-body BYTES] [--read-deadline-ms MS] [--monitor-socket PATH]";

struct Args {
    broker_uid: u32,
    listen: SocketAddr,
    ca_out: PathBuf,
    config: ProxyConfig,
    monitor_socket: Option<PathBuf>,
    defeat_skip_drop_counter: bool,
    defeat_leak_request_line: bool,
}

fn hex16(name: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{name} must be 32 hex digits");
    if v.len() != 32 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn roots_from(path: &str) -> Result<rustls::RootCertStore, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;
    let mut roots = rustls::RootCertStore::empty();
    for cert in
        CertificateDer::pem_file_iter(path).map_err(|e| format!("--upstream-ca {path:?}: {e}"))?
    {
        let cert = cert.map_err(|e| format!("--upstream-ca {path:?}: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("--upstream-ca {path:?}: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("--upstream-ca {path:?} holds no certificate"));
    }
    Ok(roots)
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let (mut core_socket, mut broker_uid, mut session_id, mut incarnation_id) =
        (None, None, None, None);
    let (mut listen, mut ca_out, mut upstream_ca, mut path) = (None, None, None, None);
    let (mut adapter, mut auth_header) = (None, None);
    let mut auth_prefix = String::new();
    let (mut methods, mut dests, mut scopes) = (Vec::new(), BTreeSet::new(), Vec::new());
    let mut max_body = 65_536usize;
    let mut read_deadline = Duration::from_secs(10);
    let mut monitor_socket: Option<PathBuf> = None;
    let (mut defeat_skip_drop_counter, mut defeat_leak_request_line) = (false, false);
    #[cfg(feature = "test-plaintext-upstream")]
    let mut pin: Option<SocketAddr> = None;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--core-socket" => core_socket = Some(PathBuf::from(value()?)),
            "--broker-uid" => {
                let v = value()?;
                broker_uid = Some(v.parse::<u32>().map_err(|_| format!("invalid UID {v:?}"))?);
            }
            "--session-id" => session_id = Some(hex16("--session-id", &value()?)?),
            "--incarnation-id" => incarnation_id = Some(hex16("--incarnation-id", &value()?)?),
            "--listen" => {
                let v = value()?;
                listen = Some(
                    v.parse::<SocketAddr>()
                        .map_err(|_| format!("--listen must be IP:PORT, got {v:?}"))?,
                );
            }
            "--ca-out" => ca_out = Some(PathBuf::from(value()?)),
            "--upstream-ca" => upstream_ca = Some(value()?),
            "--path" => path = Some(value()?),
            "--adapter" => adapter = Some(value()?),
            "--auth-header" => auth_header = Some(value()?),
            "--auth-prefix" => auth_prefix = value()?,
            "--method" => methods.push(value()?),
            "--allow-destination" => {
                dests.insert(value()?);
            }
            "--scope" => scopes.push(value()?),
            "--max-body" => {
                let v = value()?;
                max_body = v.parse().map_err(|_| format!("invalid --max-body {v:?}"))?;
            }
            "--read-deadline-ms" => {
                let v = value()?;
                let ms: u64 = v
                    .parse()
                    .map_err(|_| format!("invalid --read-deadline-ms {v:?}"))?;
                read_deadline = Duration::from_millis(ms.max(1));
            }
            "--monitor-socket" => monitor_socket = Some(PathBuf::from(value()?)),
            // Test builds only: defeat runs of the event transport.
            #[cfg(feature = "test-plaintext-upstream")]
            "--test-defeat-skip-drop-counter" => defeat_skip_drop_counter = true,
            #[cfg(feature = "test-plaintext-upstream")]
            "--test-defeat-leak-request-line" => defeat_leak_request_line = true,
            // Test builds only: pins the upstream address, which skips the
            // public-address check. The flag does not exist in a release build.
            #[cfg(feature = "test-plaintext-upstream")]
            "--test-pin-upstream" => {
                let v = value()?;
                pin = Some(v.parse().map_err(|_| format!("invalid pin {v:?}"))?);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let need = |name: &str| format!("{name} is required");
    if methods.is_empty() {
        return Err(need("--method"));
    }
    if dests.is_empty() {
        return Err(need("--allow-destination"));
    }
    let spec = AdapterSpec {
        name: adapter.ok_or_else(|| need("--adapter"))?,
        methods,
        auth_header: auth_header.ok_or_else(|| need("--auth-header"))?,
        auth_prefix,
        extra_auth_fields: vec![],
        forbidden_headers: vec![],
        forbidden_query_params: vec![],
        max_body,
        allow_empty_segments: false,
        body_selector: None,
        operations: vec![],
    };
    spec.validate()
        .map_err(|e| format!("adapter settings are invalid: {e:?}"))?;
    let config = ProxyConfig {
        core_socket: core_socket.ok_or_else(|| need("--core-socket"))?,
        session_id: session_id.ok_or_else(|| need("--session-id"))?,
        vault_path: path.ok_or_else(|| need("--path"))?,
        scopes,
        incarnation_id: incarnation_id.ok_or_else(|| need("--incarnation-id"))?,
        secret: Vec::new(),
        secret_source: Some(SecretSource::default()),
        adapter_spec: spec,
        allowed_destinations: dests,
        upstream_ca_roots: roots_from(&upstream_ca.ok_or_else(|| need("--upstream-ca"))?)?,
        #[cfg(feature = "test-plaintext-upstream")]
        upstream_addr_override: pin,
        #[cfg(not(feature = "test-plaintext-upstream"))]
        upstream_addr_override: None,
        max_buffer: crate::proxy::DEFAULT_MAX_BUFFER,
        defeat_framing: false,
        defeat_destination: false,
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        clock: None,
        read_deadline,
        #[cfg(feature = "test-plaintext-upstream")]
        plaintext_upstream_for_test: false,
    };
    Ok(Args {
        broker_uid: broker_uid.ok_or_else(|| need("--broker-uid"))?,
        listen: listen.ok_or_else(|| need("--listen"))?,
        ca_out: ca_out.ok_or_else(|| need("--ca-out"))?,
        config,
        monitor_socket,
        defeat_skip_drop_counter,
        defeat_leak_request_line,
    })
}

/// Refuses a process that is not exactly the configured broker UID.
fn check_identity(broker_uid: u32) -> Result<(), String> {
    crate::broker_identity::check_own_identity(broker_uid).map_err(|e| e.to_string())
}

/// The `ccsd-proxy` program. See [the contract](crate::programs).
pub fn ccsd_proxy(args: Vec<std::ffi::OsString>) -> ExitCode {
    // What `#[tokio::main]` builds: a multi-thread runtime with every driver.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed building the Runtime")
        .block_on(serve(args))
}

async fn serve(args: Vec<std::ffi::OsString>) -> ExitCode {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args = match parse_args(super::utf8_args(args)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ccsd-proxy: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = check_identity(args.broker_uid) {
        eprintln!("ccsd-proxy: {e}");
        return ExitCode::from(2);
    }
    let ca = match PerRunCa::generate() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ccsd-proxy: cannot make the per-run CA: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Only the public certificate is written. The CA key stays in memory.
    if let Err(e) = std::fs::write(&args.ca_out, ca.cert_pem()) {
        eprintln!("ccsd-proxy: cannot write {}: {e}", args.ca_out.display());
        return ExitCode::FAILURE;
    }
    let (monitor_socket, skip, leak) = (
        args.monitor_socket.clone(),
        args.defeat_skip_drop_counter,
        args.defeat_leak_request_line,
    );
    let server = match ProxyServer::bind(args.listen, args.config, ca).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ccsd-proxy: cannot bind {}: {e}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    let emitter = monitor_socket.map(|p| {
        #[cfg(feature = "test-plaintext-upstream")]
        if skip {
            return std::sync::Arc::new(EventEmitter::connect_defeat_skip_drop_counter(p));
        }
        std::sync::Arc::new(EventEmitter::connect(p))
    });
    let _ = skip;
    let server = match &emitter {
        Some(e) => server.with_events(EventSink {
            emitter: std::sync::Arc::clone(e),
            defeat_leak_request_line: leak,
        }),
        None => server,
    };
    let (mut sigint, mut sigterm) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(i), Ok(t)) => (i, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("ccsd-proxy: cannot install signal handlers: {e}");
            return ExitCode::FAILURE;
        }
    };
    match server.local_addr() {
        Ok(a) => println!("listening {a}"),
        Err(e) => {
            eprintln!("ccsd-proxy: {e}");
            return ExitCode::FAILURE;
        }
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let outcome = tokio::select! {
        r = server.run() => r,
        _ = sigint.recv() => Ok(()),
        _ = sigterm.recv() => Ok(()),
    };
    if let Some(e) = &emitter {
        // Tells the monitor this end is clean, so quiet is not a fault.
        e.shutdown();
    }
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccsd-proxy: {e}");
            ExitCode::FAILURE
        }
    }
}
