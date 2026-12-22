//! `ccsd-pg-broker`: the Postgres static-key broker as its own process
//! (ADR 0008 broker role, ADR 0013).
//!
//! ```text
//! ccsd-pg-broker --core-socket PATH --broker-uid UID
//!     --session-id HEX32 --incarnation-id HEX32
//!     --socket-dir DIR --socket-number N --upstream HOST:PORT
//!     --path VAULT_PATH --database NAME --role NAME
//!     [--scope SCOPE ...] [--handshake-timeout-ms MS] [--core-timeout-ms MS]
//!     [--upstream-tls-ca PEM_FILE --upstream-tls-name NAME
//!      [--channel-binding prefer|require]]
//! ```
//!
//! Rotation mode (ADR 0014): with `--rotation-admin-path`, the broker also polls
//! core for rotation orders and rotates the role's password through a blue/green
//! pair of login roles. Flags: `--rotation-admin-path VAULT_PATH
//! --rotation-admin-role NAME --rotation-admin-owner-uid UID --rotation-group NAME
//! --rotation-blue NAME --rotation-green NAME [--rotation-poll-ms MS]
//! [--rotation-timeout-ms MS]`. The vault entry is then `<login>:<password>`.
//!
//! With `--upstream-tls-ca` and `--upstream-tls-name` the broker reaches the
//! upstream over TLS, trusting only the certificates in the PEM file and
//! requiring a server certificate valid for the name. Without them the
//! upstream must be a loopback address. Channel binding defaults to `prefer`.
//!
//! Run it as the broker UID core is configured with for this provider
//! identity (`runtime::Config::brokers`). It refuses to start when its real or
//! effective UID differs from `--broker-uid`, or is root. That check is the
//! operator's guard against a wrong service account. Core's own check is the
//! security boundary: core reads this process's kernel UID from its socket and
//! refuses a password to any other UID.
//!
//! The process serves `<socket-dir>/.s.PGSQL.<n>` for the workload and asks
//! core over `--core-socket` for every connection ([`WireCore`]). The password
//! arrives only in core's reply, never in argv, the environment or a file. It
//! removes its endpoint socket on SIGINT or SIGTERM.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::pg_broker::{ChannelBindingMode, PgBroker, PgBrokerConfig, UpstreamTls, WireCore};
use crate::pg_rotation::{PgRotationAdapter, RotationConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str = "usage: ccsd-pg-broker --core-socket PATH --broker-uid UID \
--session-id HEX32 --incarnation-id HEX32 --socket-dir DIR --socket-number N \
--upstream HOST:PORT --path VAULT_PATH --database NAME --role NAME \
[--scope SCOPE ...] [--handshake-timeout-ms MS] [--core-timeout-ms MS] \
[--upstream-tls-ca PEM_FILE --upstream-tls-name NAME [--channel-binding prefer|require]] \
[--rotation-admin-path VAULT_PATH --rotation-admin-role NAME --rotation-admin-owner-uid UID \
--rotation-group NAME --rotation-blue NAME --rotation-green NAME \
[--rotation-poll-ms MS] [--rotation-timeout-ms MS]]";

struct Args {
    #[cfg(feature = "test-defeat-connect-retry")]
    defeat_connect_retry: bool,
    broker_uid: u32,
    core: WireCore,
    broker: PgBrokerConfig,
    /// Rotation mode: the adapter's configuration and its poll interval.
    rotation: Option<(RotationConfig, Duration)>,
}

/// Set by SIGINT and SIGTERM to stop the rotation thread.
static STOP: AtomicBool = AtomicBool::new(false);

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

/// The trusted roots: every certificate in a PEM file, and at least one.
fn roots_from(path: &str) -> Result<rustls::RootCertStore, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("--upstream-tls-ca {path:?}: {e}"))?
    {
        let cert = cert.map_err(|e| format!("--upstream-tls-ca {path:?}: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("--upstream-tls-ca {path:?}: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("--upstream-tls-ca {path:?} holds no certificate"));
    }
    Ok(roots)
}

/// The upstream TLS the three flags name, or `None` when none is given.
fn upstream_tls(
    ca: Option<String>,
    name: Option<String>,
    binding: Option<String>,
) -> Result<Option<UpstreamTls>, String> {
    let mode = match binding.as_deref() {
        None | Some("prefer") => ChannelBindingMode::Prefer,
        Some("require") => ChannelBindingMode::Require,
        Some(v) => {
            return Err(format!(
                "--channel-binding must be prefer or require, got {v:?}"
            ))
        }
    };
    match (ca, name) {
        (None, None) if binding.is_none() => Ok(None),
        (Some(ca), Some(name)) => UpstreamTls::new(roots_from(&ca)?, &name, mode)
            .map(Some)
            .map_err(|e| e.to_string()),
        _ => Err("--upstream-tls-ca and --upstream-tls-name go together".into()),
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let (mut core_socket, mut broker_uid, mut session_id, mut incarnation_id) =
        (None, None, None, None);
    let (mut socket_dir, mut socket_number, mut upstream) = (None, None, None);
    let (mut path, mut database, mut role) = (None, None, None);
    let mut scopes = BTreeSet::new();
    let mut handshake_timeout = Duration::from_secs(30);
    let mut core_timeout = Duration::from_secs(10);
    let (mut tls_ca, mut tls_name, mut binding) = (None, None, None);
    let (mut admin_path, mut admin_role, mut admin_owner) = (None, None, None);
    let (mut group, mut blue, mut green) = (None, None, None);
    let mut rotation_poll = Duration::from_millis(500);
    let mut rotation_timeout = Duration::from_secs(10);
    #[cfg(feature = "test-defeat-pg-rotation")]
    let mut defeat = crate::pg_rotation::Defeat::None;
    #[cfg(feature = "test-defeat-connect-retry")]
    let mut defeat_connect_retry = false;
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
            "--socket-dir" => socket_dir = Some(PathBuf::from(value()?)),
            "--socket-number" => {
                let v = value()?;
                socket_number = Some(
                    v.parse::<u16>()
                        .map_err(|_| format!("invalid socket number {v:?}"))?,
                );
            }
            "--upstream" => {
                let v = value()?;
                upstream = Some(
                    v.parse::<std::net::SocketAddr>()
                        .map_err(|_| format!("--upstream must be IP:PORT, got {v:?}"))?,
                );
            }
            "--path" => path = Some(value()?),
            "--database" => database = Some(value()?),
            "--role" => role = Some(value()?),
            "--scope" => {
                scopes.insert(value()?);
            }
            "--handshake-timeout-ms" => {
                handshake_timeout = millis("--handshake-timeout-ms", &value()?)?
            }
            "--core-timeout-ms" => core_timeout = millis("--core-timeout-ms", &value()?)?,
            "--upstream-tls-ca" => tls_ca = Some(value()?),
            "--upstream-tls-name" => tls_name = Some(value()?),
            "--channel-binding" => binding = Some(value()?),
            "--rotation-admin-path" => admin_path = Some(value()?),
            "--rotation-admin-role" => admin_role = Some(value()?),
            "--rotation-admin-owner-uid" => {
                let v = value()?;
                admin_owner = Some(v.parse::<u32>().map_err(|_| format!("invalid UID {v:?}"))?);
            }
            "--rotation-group" => group = Some(value()?),
            "--rotation-blue" => blue = Some(value()?),
            "--rotation-green" => green = Some(value()?),
            "--rotation-poll-ms" => rotation_poll = millis("--rotation-poll-ms", &value()?)?,
            "--rotation-timeout-ms" => {
                rotation_timeout = millis("--rotation-timeout-ms", &value()?)?
            }
            #[cfg(feature = "test-defeat-pg-rotation")]
            "--test-defeat-pg-retire-skip" => {
                defeat = crate::pg_rotation::Defeat::RetireSkipsNologin
            }
            #[cfg(feature = "test-defeat-pg-rotation")]
            "--test-defeat-pg-terminate-skip" => {
                defeat = crate::pg_rotation::Defeat::RetireSkipsTerminate
            }
            #[cfg(feature = "test-defeat-pg-rotation")]
            "--test-defeat-pg-canary-pass" => {
                defeat = crate::pg_rotation::Defeat::CanaryAlwaysPasses
            }
            #[cfg(feature = "test-defeat-pg-rotation")]
            "--test-defeat-pg-stage-reuse" => {
                defeat = crate::pg_rotation::Defeat::StageReusesOldPassword
            }
            #[cfg(feature = "test-defeat-connect-retry")]
            "--test-defeat-connect-retry" => defeat_connect_retry = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let need = |name: &str| format!("{name} is required");
    let rotating = admin_path.is_some()
        || admin_role.is_some()
        || admin_owner.is_some()
        || group.is_some()
        || blue.is_some()
        || green.is_some();
    let (upstream_addr, database_name, scope_set) = (
        upstream.ok_or_else(|| need("--upstream"))?,
        database.ok_or_else(|| need("--database"))?,
        scopes,
    );
    let upstream_tls = upstream_tls(tls_ca, tls_name, binding)?;
    let rotation = if rotating {
        let cfg = RotationConfig {
            upstream: upstream_addr,
            upstream_tls: upstream_tls.clone(),
            database: database_name.clone(),
            group: group.ok_or_else(|| need("--rotation-group"))?,
            pair: (
                blue.ok_or_else(|| need("--rotation-blue"))?,
                green.ok_or_else(|| need("--rotation-green"))?,
            ),
            admin_path: admin_path.ok_or_else(|| need("--rotation-admin-path"))?,
            admin_role: admin_role.ok_or_else(|| need("--rotation-admin-role"))?,
            admin_owner_uid: admin_owner.ok_or_else(|| need("--rotation-admin-owner-uid"))?,
            scopes: scope_set.clone(),
            timeout: rotation_timeout,
            #[cfg(feature = "test-defeat-pg-rotation")]
            defeat,
        };
        cfg.validate()?;
        Some((cfg, rotation_poll))
    } else {
        None
    };
    Ok(Args {
        #[cfg(feature = "test-defeat-connect-retry")]
        defeat_connect_retry,
        rotation,
        broker_uid: broker_uid.ok_or_else(|| need("--broker-uid"))?,
        core: WireCore {
            socket: core_socket.ok_or_else(|| need("--core-socket"))?,
            session_id: session_id.ok_or_else(|| need("--session-id"))?,
            incarnation_id: incarnation_id.ok_or_else(|| need("--incarnation-id"))?,
            timeout: core_timeout,
        },
        broker: PgBrokerConfig {
            socket_dir: socket_dir.ok_or_else(|| need("--socket-dir"))?,
            socket_number: socket_number.ok_or_else(|| need("--socket-number"))?,
            upstream: upstream_addr,
            upstream_tls,
            path: path.ok_or_else(|| need("--path"))?,
            database: database_name,
            role: role.ok_or_else(|| need("--role"))?,
            scopes: scope_set,
            handshake_timeout,
            login_from_secret: rotating,
        },
    })
}

/// Refuses a process that is not exactly the configured broker UID.
fn check_identity(broker_uid: u32) -> Result<(), String> {
    crate::broker_identity::check_own_identity(broker_uid).map_err(|e| e.to_string())
}

/// The rotation poll (ADR 0014): asks core for this broker's rotation orders
/// and carries each out with the Postgres adapter. A thread of its own, because
/// the adapter blocks on Postgres and on core's socket.
fn rotation_loop(cfg: RotationConfig, core: WireCore, poll: Duration) {
    use crate::provider_client::ProviderClient;
    use crate::rotation_client::RotationCarrier;
    let mut client = ProviderClient::new(&core.socket);
    client.timeout = core.timeout;
    let adapter = match PgRotationAdapter::new(cfg, core) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ccsd-pg-broker: rotation adapter did not start: {e}");
            return;
        }
    };
    let carrier = RotationCarrier::new(&client, &adapter);
    let log = |line: &str| eprintln!("ccsd-pg-broker: {line}");
    crate::provider_broker::run_rotation_only(&carrier, poll, &log, &STOP);
}

/// The `ccsd-pg-broker` program. See [the contract](crate::programs).
pub fn ccsd_pg_broker(args: Vec<std::ffi::OsString>) -> ExitCode {
    // What `#[tokio::main]` builds: a multi-thread runtime with every driver.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed building the Runtime")
        .block_on(serve(args))
}

async fn serve(args: Vec<std::ffi::OsString>) -> ExitCode {
    let args = match parse_args(super::utf8_args(args)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ccsd-pg-broker: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = check_identity(args.broker_uid) {
        eprintln!("ccsd-pg-broker: {e}");
        return ExitCode::from(2);
    }
    let socket = args.broker.socket_path();
    if let Some((cfg, poll)) = args.rotation {
        let core = args.core.clone();
        let spawned = std::thread::Builder::new()
            .name("rotation".into())
            .spawn(move || rotation_loop(cfg, core, poll));
        if let Err(e) = spawned {
            eprintln!("ccsd-pg-broker: cannot start the rotation thread: {e}");
            return ExitCode::FAILURE;
        }
    }
    let broker = match PgBroker::bind(args.broker, Arc::new(args.core)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("ccsd-pg-broker: cannot bind {}: {e}", socket.display());
            return ExitCode::FAILURE;
        }
    };
    #[cfg(feature = "test-defeat-connect-retry")]
    let broker = if args.defeat_connect_retry {
        broker.defeat_connect_retry()
    } else {
        broker
    };
    let (mut sigint, mut sigterm) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(i), Ok(t)) => (i, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("ccsd-pg-broker: cannot install signal handlers: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("ccsd-pg-broker: listening on {}", socket.display());
    // Dropping the broker removes the endpoint socket.
    let outcome = tokio::select! {
        r = broker.run() => r,
        _ = sigint.recv() => Ok(()),
        _ = sigterm.recv() => Ok(()),
    };
    STOP.store(true, Ordering::SeqCst);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccsd-pg-broker: {e}");
            ExitCode::FAILURE
        }
    }
}
