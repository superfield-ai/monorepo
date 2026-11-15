//! `ccsd-provider-broker`: the GitHub App provider broker as its own process
//! (ADR 0002, ADR 0008 broker role).
//!
//! ```text
//! ccsd-provider-broker --core-socket PATH --broker-uid UID
//!     --session-id HEX32 --incarnation-id HEX32 --path VAULT_PATH
//!     --app-id N --installation-id N
//!     --api-addr IP:PORT --api-tls-ca PEM_FILE --api-tls-name NAME
//!     --scope PERMISSION:LEVEL ... --allowed-scope PERMISSION:LEVEL ...
//!     [--destination NAME] [--upstream-lifetime-secs N]
//!     [--poll-ms MS] [--core-timeout-ms MS]
//! ```
//!
//! Run it as the broker UID core is configured with for this provider
//! identity (`runtime::Config::brokers`). It refuses to start as root or as
//! any other UID. Core's own check of the socket's kernel peer UID is the
//! security boundary. No secret is in an argument, the environment, a file or
//! a log line. The App JWT signature comes from the signer seam
//! ([`ccsd_core::provider_github::AppJwtSigner`]).
//!
//! Honest scope. Built and proven against a fixture GitHub App server only.
//! The default build has no signer: the real RS256 signer is the separate
//! feature `ccsd-m2-github-app-rs256-signer`, so this binary refuses to start
//! until that lands. The feature `test-fixture-app-signer` (tests only) links
//! a fixture signer.
//!
//! Exit status: 0 after a signal, 2 for a refused start, 3 when core rejected
//! the mint (the token was revoked), 4 when nothing was issued, 5 when the
//! outcome is unknown.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ccsd_core::provider_broker::{run, BrokerConfig};

const USAGE: &str = "usage: ccsd-provider-broker --core-socket PATH --broker-uid UID \
--session-id HEX32 --incarnation-id HEX32 --path VAULT_PATH --app-id N --installation-id N \
--api-addr IP:PORT --api-tls-ca PEM_FILE --api-tls-name NAME \
--scope PERMISSION:LEVEL ... --allowed-scope PERMISSION:LEVEL ... \
[--destination NAME] [--upstream-lifetime-secs N] [--poll-ms MS] [--core-timeout-ms MS]";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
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

fn millis(name: &str, v: &str) -> Result<Duration, String> {
    match v.parse::<u64>() {
        Ok(ms) if ms > 0 => Ok(Duration::from_millis(ms)),
        _ => Err(format!("{name} must be a positive number of milliseconds")),
    }
}

fn number(name: &str, v: &str) -> Result<u64, String> {
    v.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{name} must be a positive number"))
}

/// The trusted roots: every certificate in a PEM file, and at least one.
fn roots_from(path: &str) -> Result<rustls::RootCertStore, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;
    let mut roots = rustls::RootCertStore::empty();
    for cert in
        CertificateDer::pem_file_iter(path).map_err(|e| format!("--api-tls-ca {path:?}: {e}"))?
    {
        let cert = cert.map_err(|e| format!("--api-tls-ca {path:?}: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("--api-tls-ca {path:?}: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("--api-tls-ca {path:?} holds no certificate"));
    }
    Ok(roots)
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<(u32, BrokerConfig), String> {
    let (mut core_socket, mut broker_uid, mut session_id, mut incarnation_id) =
        (None, None, None, None);
    let (mut path, mut app_id, mut installation_id) = (None, None, None);
    let (mut api_addr, mut tls_ca, mut tls_name, mut destination) = (None, None, None, None);
    let (mut scopes, mut allowed) = (BTreeSet::new(), BTreeSet::new());
    let mut lifetime = 3600;
    let mut poll = Duration::from_millis(500);
    let mut core_timeout = Duration::from_secs(10);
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
            "--path" => path = Some(value()?),
            "--app-id" => app_id = Some(number("--app-id", &value()?)?),
            "--installation-id" => installation_id = Some(number("--installation-id", &value()?)?),
            "--api-addr" => {
                let v = value()?;
                api_addr = Some(
                    v.parse::<SocketAddr>()
                        .map_err(|_| format!("--api-addr must be IP:PORT, got {v:?}"))?,
                );
            }
            "--api-tls-ca" => tls_ca = Some(value()?),
            "--api-tls-name" => tls_name = Some(value()?),
            "--scope" => {
                scopes.insert(value()?);
            }
            "--allowed-scope" => {
                allowed.insert(value()?);
            }
            "--destination" => destination = Some(value()?),
            "--upstream-lifetime-secs" => lifetime = number("--upstream-lifetime-secs", &value()?)?,
            "--poll-ms" => poll = millis("--poll-ms", &value()?)?,
            "--core-timeout-ms" => core_timeout = millis("--core-timeout-ms", &value()?)?,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let need = |name: &str| format!("{name} is required");
    if scopes.is_empty() {
        return Err(need("--scope"));
    }
    if allowed.is_empty() {
        return Err(need("--allowed-scope"));
    }
    let ca = tls_ca.ok_or_else(|| need("--api-tls-ca"))?;
    Ok((
        broker_uid.ok_or_else(|| need("--broker-uid"))?,
        BrokerConfig {
            core_socket: core_socket.ok_or_else(|| need("--core-socket"))?,
            core_timeout,
            session_id: session_id.ok_or_else(|| need("--session-id"))?,
            incarnation_id: incarnation_id.ok_or_else(|| need("--incarnation-id"))?,
            path: path.ok_or_else(|| need("--path"))?,
            scopes,
            destination,
            upstream_lifetime_secs: lifetime,
            app_id: app_id.ok_or_else(|| need("--app-id"))?,
            installation_id: installation_id.ok_or_else(|| need("--installation-id"))?,
            api_addr: api_addr.ok_or_else(|| need("--api-addr"))?,
            api_name: tls_name.ok_or_else(|| need("--api-tls-name"))?,
            roots: roots_from(&ca)?,
            allowed_scopes: allowed,
            poll,
        },
    ))
}

/// Refuses a process that is not exactly the configured broker UID.
fn check_identity(broker_uid: u32) -> Result<(), String> {
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid == 0 || euid == 0 {
        return Err("refusing to run as root: run as the configured broker UID".into());
    }
    if uid != broker_uid || euid != broker_uid {
        return Err(format!(
            "running as uid {uid} (effective {euid}), not the configured broker UID {broker_uid}"
        ));
    }
    Ok(())
}

#[cfg(feature = "test-fixture-app-signer")]
fn run_with_signer(cfg: BrokerConfig) -> ExitCode {
    use ccsd_core::provider_broker::fixture_signer::FixtureSigner;
    let log = |line: &str| eprintln!("ccsd-provider-broker: {line}");
    ExitCode::from(run(cfg, FixtureSigner, &log, &STOP).code())
}

#[cfg(not(feature = "test-fixture-app-signer"))]
fn run_with_signer(cfg: BrokerConfig) -> ExitCode {
    let _ = (&cfg, run::<NoSigner>);
    eprintln!(
        "ccsd-provider-broker: this build has no App JWT signer. The real RS256 signer is \
         not built yet (ccsd-m2-github-app-rs256-signer)."
    );
    ExitCode::from(2)
}

/// Never constructed: the default build has no signer to give the seam.
#[cfg(not(feature = "test-fixture-app-signer"))]
struct NoSigner;

#[cfg(not(feature = "test-fixture-app-signer"))]
impl ccsd_core::provider_github::AppJwtSigner for NoSigner {
    fn sign_rs256(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

fn main() -> ExitCode {
    let (broker_uid, cfg) = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ccsd-provider-broker: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = check_identity(broker_uid) {
        eprintln!("ccsd-provider-broker: {e}");
        return ExitCode::from(2);
    }
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    run_with_signer(cfg)
}
