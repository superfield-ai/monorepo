//! `ccsd-provider-broker`: the GitHub App provider broker as its own process
//! (ADR 0002, ADR 0008 broker role).
//!
//! ```text
//! ccsd-provider-broker --core-socket PATH --broker-uid UID
//!     --session-id HEX32 --incarnation-id HEX32 --path VAULT_PATH
//!     --app-id N --installation-id N
//!     --api-addr IP:PORT --api-tls-ca PEM_FILE --api-tls-name NAME
//!     --scope PERMISSION:LEVEL ... --allowed-scope PERMISSION:LEVEL ...
//!     --app-key-path VAULT_PATH
//!     [--destination NAME] [--upstream-lifetime-secs N]
//!     [--poll-ms MS] [--core-timeout-ms MS]
//!
//! ccsd-provider-broker --core-socket PATH --broker-uid UID
//!     --session-id HEX32 --incarnation-id HEX32 --path VAULT_PATH
//!     --forgejo-user NAME --forgejo-admin-file FILE
//!     --api-addr IP:PORT --api-tls-ca PEM_FILE --api-tls-name NAME
//!     --scope LEVEL:NAME ... --allowed-scope LEVEL:NAME ...
//!     [--destination NAME] [--upstream-lifetime-secs N]
//!     [--poll-ms MS] [--core-timeout-ms MS]
//! ```
//!
//! The second form mints a Forgejo access token for the account
//! `--forgejo-user` (`crate::provider_forgejo`, tier local-forge-provider).
//! `--forgejo-admin-file` holds `USER:PASSWORD` of the Forgejo site
//! administrator: the one secret this mode reads, from a file outside the
//! repository that only this UID may read (no group or other permission bit).
//! Forgejo tokens never expire by themselves, so the broker revokes the token
//! at Forgejo by the expiry it reported to core.
//!
//! Run it as the broker UID core is configured with for this provider
//! identity (`runtime::Config::brokers`). It refuses to start as root or as
//! any other UID. Core's own check of the socket's kernel peer UID is the
//! security boundary. No secret is in an argument, the environment, a file or
//! a log line. The App JWT signature comes from core over core's socket
//! (`crate::provider_client::CoreAppSigner`, wire types 98 and 99): core
//! holds the App private key at `--app-key-path` and signs only a well-formed
//! App JWT for this broker UID, so this process never holds the key.
//!
//! Honest scope. The GitHub mode is built and proven against a fixture GitHub
//! App server and a test RSA key only. The Forgejo mode is proven against a
//! real local Forgejo (tier local-forge-provider). Without `--app-key-path` the binary refuses to start.
//! The feature `test-fixture-app-signer` (tests only) links a fixture signer
//! that is used only when `--app-key-path` is absent.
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

use crate::provider_broker::{run, BrokerConfig};
use crate::provider_client::CoreAppSigner;

const USAGE: &str = "usage: ccsd-provider-broker --core-socket PATH --broker-uid UID \
--session-id HEX32 --incarnation-id HEX32 --path VAULT_PATH --app-id N --installation-id N \
--api-addr IP:PORT --api-tls-ca PEM_FILE --api-tls-name NAME \
--scope PERMISSION:LEVEL ... --allowed-scope PERMISSION:LEVEL ... \
--app-key-path VAULT_PATH [--destination NAME] [--upstream-lifetime-secs N] [--poll-ms MS] [--core-timeout-ms MS]
   or: ccsd-provider-broker ... --forgejo-user NAME --forgejo-admin-file FILE (no --app-id, --installation-id, --app-key-path)";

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

/// The Forgejo mode's own flags.
struct ForgejoArgs {
    user: String,
    admin_file: String,
}

type Parsed = (u32, BrokerConfig, Option<String>, Option<ForgejoArgs>);

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Parsed, String> {
    let (mut core_socket, mut broker_uid, mut session_id, mut incarnation_id) =
        (None, None, None, None);
    let (mut path, mut app_id, mut installation_id) = (None, None, None);
    let mut app_key_path = None;
    let (mut forgejo_user, mut forgejo_admin_file) = (None, None);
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
            "--app-key-path" => app_key_path = Some(value()?),
            "--forgejo-user" => forgejo_user = Some(value()?),
            "--forgejo-admin-file" => forgejo_admin_file = Some(value()?),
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
    let forgejo = match (forgejo_user, forgejo_admin_file) {
        (None, None) => None,
        (Some(user), Some(admin_file)) => {
            if app_id.is_some() || installation_id.is_some() || app_key_path.is_some() {
                return Err(
                    "--forgejo-user takes no --app-id, --installation-id or --app-key-path".into(),
                );
            }
            if !crate::provider_forgejo::valid_user(&user) {
                return Err(format!("invalid --forgejo-user {user:?}"));
            }
            // The GitHub fields are not read in this mode.
            app_id = Some(0);
            installation_id = Some(0);
            Some(ForgejoArgs { user, admin_file })
        }
        _ => return Err("--forgejo-user and --forgejo-admin-file go together".into()),
    };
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
        app_key_path,
        forgejo,
    ))
}

/// Reads the Forgejo administrator's `USER:PASSWORD`. Refuses a file another
/// UID owns or that a group or other may read.
fn read_admin_file(path: &str) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
    use std::os::unix::fs::MetadataExt;
    let bad = |e: &str| format!("--forgejo-admin-file {path:?}: {e}");
    let meta = std::fs::metadata(path).map_err(|e| bad(&e.to_string()))?;
    // SAFETY: getuid has no preconditions.
    if meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err(bad(
            "must be owned by this UID with no group or other permission",
        ));
    }
    let mut text = zeroize::Zeroizing::new(std::fs::read(path).map_err(|e| bad(&e.to_string()))?);
    while text.last().is_some_and(|b| b.is_ascii_whitespace()) {
        text.pop();
    }
    if text.len() < 3 || !text.contains(&b':') || text.len() > 512 {
        return Err(bad("must hold USER:PASSWORD"));
    }
    Ok(text)
}

/// The Forgejo mode: mints with `provider_forgejo::Forgejo` and revokes the
/// token at Forgejo by the expiry it reported.
fn run_forgejo(cfg: BrokerConfig, f: ForgejoArgs) -> ExitCode {
    use crate::provider_broker::{run_adapter, Expiry};
    use crate::provider_forgejo::{basic_auth, Forgejo};
    use crate::provider_github::TlsTransport;
    let log = |line: &str| eprintln!("ccsd-provider-broker: {line}");
    let admin = match read_admin_file(&f.admin_file) {
        Ok(a) => a,
        Err(e) => {
            log(&e);
            return ExitCode::from(2);
        }
    };
    let adapter = Forgejo {
        transport: TlsTransport {
            addr: cfg.api_addr,
            server_name: cfg.api_name.clone(),
            roots: cfg.roots.clone(),
        },
        clock: std::sync::Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        }),
        admin_auth: basic_auth(&admin),
        user: f.user,
        scopes: cfg.allowed_scopes.clone(),
        min_lifetime_secs: 1,
        max_lifetime_secs: cfg.upstream_lifetime_secs,
    };
    drop(admin);
    ExitCode::from(run_adapter(&cfg, &adapter, Expiry::Broker, &log, &STOP).code())
}

/// Refuses a process that is not exactly the configured broker UID.
fn check_identity(broker_uid: u32) -> Result<(), String> {
    crate::broker_identity::check_own_identity(broker_uid).map_err(|e| e.to_string())
}

/// Runs with core's signer when `--app-key-path` is given. Without it, only a
/// test build (feature `test-fixture-app-signer`) has a signer, a fixture.
fn run_with_signer(cfg: BrokerConfig, app_key_path: Option<String>) -> ExitCode {
    let log = |line: &str| eprintln!("ccsd-provider-broker: {line}");
    if let Some(path) = app_key_path {
        let signer = CoreAppSigner::new(&cfg.core_socket, cfg.core_timeout, path);
        return ExitCode::from(run(cfg, signer, &log, &STOP).code());
    }
    run_without_key_path(cfg, &log)
}

#[cfg(feature = "test-fixture-app-signer")]
fn run_without_key_path(cfg: BrokerConfig, log: &dyn Fn(&str)) -> ExitCode {
    use crate::provider_broker::fixture_signer::FixtureSigner;
    ExitCode::from(run(cfg, FixtureSigner, log, &STOP).code())
}

#[cfg(not(feature = "test-fixture-app-signer"))]
fn run_without_key_path(_cfg: BrokerConfig, _log: &dyn Fn(&str)) -> ExitCode {
    if let Err(e) = crate::broker_identity::signer_check(false) {
        eprintln!("ccsd-provider-broker: {e}");
    }
    ExitCode::from(2)
}

/// The fixture rotation mode: serves rotation orders against a fixture
/// provider and mints nothing. Test builds only (feature
/// `test-fixture-rotation-adapter`). Flags: `--core-socket PATH --broker-uid UID
/// --rotation-fixture-addr IP:PORT [--poll-ms MS] [--core-timeout-ms MS]
/// [--provider-timeout-ms MS] [--test-defeat-ambiguous-report]
/// [--test-defeat-no-inspect] [--test-defeat-reconcile-retry]`.
#[cfg(feature = "test-fixture-rotation-adapter")]
fn fixture_rotation_mode(args: &[String]) -> ExitCode {
    use crate::provider_broker::run_rotation_only;
    use crate::provider_client::ProviderClient;
    use crate::rotation_client::RotationCarrier;
    use crate::rotation_fixture::FixtureRotationAdapter;
    let usage = |e: String| {
        eprintln!("ccsd-provider-broker: {e}\n{USAGE}");
        ExitCode::from(2)
    };
    let (mut socket, mut uid, mut addr) = (None, None, None);
    let mut poll = Duration::from_millis(100);
    let mut core_timeout = Duration::from_secs(10);
    let mut provider_timeout = Duration::from_secs(2);
    let mut defeat = false;
    let mut defeat_reconcile = 0u8;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        let r: Result<(), String> = (|| {
            match arg.as_str() {
                "--core-socket" => socket = Some(PathBuf::from(value()?)),
                "--broker-uid" => {
                    let v = value()?;
                    uid = Some(v.parse::<u32>().map_err(|_| format!("invalid UID {v:?}"))?);
                }
                "--rotation-fixture-addr" => {
                    let v = value()?;
                    addr = Some(
                        v.parse::<SocketAddr>()
                            .map_err(|_| format!("bad address {v:?}"))?,
                    );
                }
                "--poll-ms" => poll = millis("--poll-ms", &value()?)?,
                "--core-timeout-ms" => core_timeout = millis("--core-timeout-ms", &value()?)?,
                "--provider-timeout-ms" => {
                    provider_timeout = millis("--provider-timeout-ms", &value()?)?
                }
                "--test-defeat-ambiguous-report" => defeat = true,
                "--test-defeat-no-inspect" => defeat_reconcile = 1,
                "--test-defeat-reconcile-retry" => defeat_reconcile = 2,
                other => return Err(format!("unknown argument {other:?}")),
            }
            Ok(())
        })();
        if let Err(e) = r {
            return usage(e);
        }
    }
    let (Some(socket), Some(uid), Some(addr)) = (socket, uid, addr) else {
        return usage(
            "--core-socket, --broker-uid and --rotation-fixture-addr are required".into(),
        );
    };
    if let Err(e) = check_identity(uid) {
        eprintln!("ccsd-provider-broker: {e}");
        return ExitCode::from(2);
    }
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
    let adapter = FixtureRotationAdapter {
        addr,
        timeout: provider_timeout,
    };
    let mut client = ProviderClient::new(&socket);
    client.timeout = core_timeout;
    #[allow(unused_mut)]
    let mut carrier = RotationCarrier::new(&client, &adapter);
    #[cfg(feature = "test-defeat-ambiguous-report")]
    {
        carrier.defeat_ambiguous_as_failed = defeat;
    }
    #[cfg(not(feature = "test-defeat-ambiguous-report"))]
    let _ = defeat;
    #[cfg(feature = "test-defeat-rotation-reconcile")]
    {
        carrier.defeat_reconcile = defeat_reconcile;
    }
    #[cfg(not(feature = "test-defeat-rotation-reconcile"))]
    let _ = defeat_reconcile;
    let log = |line: &str| eprintln!("ccsd-provider-broker: {line}");
    run_rotation_only(&carrier, poll, &log, &STOP);
    ExitCode::SUCCESS
}

/// The `ccsd-provider-broker` program. See [the contract](crate::programs).
pub fn ccsd_provider_broker(args: Vec<std::ffi::OsString>) -> ExitCode {
    #[cfg(feature = "test-fixture-rotation-adapter")]
    {
        let all: Vec<String> = super::utf8_args(args.clone()).collect();
        if all.iter().any(|a| a == "--rotation-fixture-addr") {
            return fixture_rotation_mode(&all);
        }
    }
    let (broker_uid, cfg, app_key_path, forgejo) = match parse_args(super::utf8_args(args)) {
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
    if let Some(f) = forgejo {
        return run_forgejo(cfg, f);
    }
    run_with_signer(cfg, app_key_path)
}
