//! The provider broker as a process body (ADR 0002, ADR 0008): the GitHub App
//! adapter ([`run`]) and any other [`ProviderAdapter`] ([`run_adapter`]), such
//! as the Forgejo adapter of `provider_forgejo.rs`, whose tokens never expire
//! by themselves, so the broker revokes them at the expiry it reported
//! ([`Expiry::Broker`]).
//!
//! `programs/ccsd_provider_broker.rs` reads its config and calls [`run`]. The body
//! lives here so tests and the future real signer reach the same seam: the
//! App JWT signer is a parameter ([`AppJwtSigner`]), never a field of a config.
//!
//! What it does. It reserves one mint with core over core's socket, mints an
//! installation token at the configured API through [`GithubApp`] and
//! [`TlsTransport`], reports the secret-free result, keeps the token and its
//! handle in memory only, and then polls core for revocation orders and
//! carries each out at the provider. Core's verdict is honored: a rejected
//! report makes [`ProviderClient::issue`] revoke the token at the provider.
//!
//! Honest scope. The GitHub path is built and proven against the FIXTURE
//! GitHub App server only (`tests/provider_broker_process.rs`). The Forgejo
//! path of [`run_adapter`] is proven against a real local Forgejo
//! (`tests/forgejo_provider_process.rs`, tier local-forge-provider). No real GitHub host, App, key or
//! installation was used. The App JWT is signed by core
//! (`provider_client::CoreAppSigner`, `app_jwt.rs`) with a TEST RSA key in
//! `tests/provider_broker_process.rs`. Without `--app-key-path` the default
//! build has no signer, so the shipped binary refuses to start. How the token
//! reaches the workload or the proxy is not built here.
//!
//! No secret is in an argument, environment variable, file or log line. The
//! token is held in a zeroizing buffer and is never formatted.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::provider::{ProviderAdapter, RevokeOutcome};
use crate::provider_client::{ProviderClient, WireIssue, WireMint};
use crate::provider_github::{AppJwtSigner, GithubApp, TlsTransport};
use crate::rotation_client::RotationCarrier;

/// Everything the broker needs, none of it a secret.
pub struct BrokerConfig {
    pub core_socket: PathBuf,
    pub core_timeout: Duration,
    pub session_id: [u8; 16],
    pub incarnation_id: [u8; 16],
    /// The vault path the mint is reserved for.
    pub path: String,
    /// The scopes this mint asks for, as `permission:level`.
    pub scopes: BTreeSet<String>,
    pub destination: Option<String>,
    pub upstream_lifetime_secs: u64,
    pub app_id: u64,
    pub installation_id: u64,
    pub api_addr: SocketAddr,
    pub api_name: String,
    pub roots: rustls::RootCertStore,
    /// The scopes this installation may ever be asked for.
    pub allowed_scopes: BTreeSet<String>,
    /// How often the broker asks core for revocation orders.
    pub poll: Duration,
}

/// How the broker's run ended. The code is the process exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Stopped by a signal after a mint core accepted.
    Stopped,
    /// Core rejected the report. The token was revoked when the provider could.
    Rejected,
    /// The provider issued nothing, or core could not be reached.
    NotIssued,
    /// A credential may exist and nobody holds it.
    Unknown,
    /// An ambiguous mint that `inspect` settled: the exposure is closed, or the
    /// credential found was revoked at the provider.
    Reconciled,
}

impl Outcome {
    pub fn code(self) -> u8 {
        match self {
            Outcome::Stopped => 0,
            Outcome::Rejected => 3,
            Outcome::NotIssued => 4,
            Outcome::Unknown => 5,
            Outcome::Reconciled => 6,
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn system_clock() -> crate::runtime::Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    })
}

/// Who ends a credential at its provider expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// The provider expires the credential itself (a GitHub installation token).
    Provider,
    /// The provider never expires it (a Forgejo 11 access token), so the broker
    /// revokes it at the provider by the expiry it reported to core.
    Broker,
}

/// Seconds before the reported provider expiry at which a broker under
/// [`Expiry::Broker`] revokes the credential, so it is gone by that expiry and
/// core still accepts the revocation report (core orders no revocation after
/// the provider expiry).
pub const BROKER_EXPIRY_LEAD_SECS: u64 = 2;

/// Mints once with the GitHub App adapter, then serves revocation orders until
/// `stop` is set. `log` gets secret-free lines only.
pub fn run<S: AppJwtSigner>(
    cfg: BrokerConfig,
    signer: S,
    log: &dyn Fn(&str),
    stop: &AtomicBool,
) -> Outcome {
    let gh = GithubApp {
        app_id: cfg.app_id,
        installation_id: cfg.installation_id,
        transport: TlsTransport {
            addr: cfg.api_addr,
            server_name: cfg.api_name.clone(),
            roots: cfg.roots.clone(),
        },
        signer,
        clock: system_clock(),
        scopes: cfg.allowed_scopes.clone(),
    };
    run_adapter(&cfg, &gh, Expiry::Provider, log, stop)
}

/// Mints once with `adapter`, then serves revocation orders until `stop` is
/// set. Only the core, session and mint fields of `cfg` are read. Under
/// [`Expiry::Broker`] the broker also revokes the credential at the provider
/// [`BROKER_EXPIRY_LEAD_SECS`] before the expiry it reported: it asks core to
/// order the revocation, carries it out and reports it, and when core cannot
/// be reached it still revokes at the provider. `log` gets secret-free lines.
pub fn run_adapter(
    cfg: &BrokerConfig,
    adapter: &dyn ProviderAdapter,
    expiry: Expiry,
    log: &dyn Fn(&str),
    stop: &AtomicBool,
) -> Outcome {
    let clock = system_clock();
    let observed_at = clock();
    let mut client = ProviderClient::new(&cfg.core_socket);
    client.timeout = cfg.core_timeout;
    let held: Mutex<HashMap<[u8; 16], Zeroizing<Vec<u8>>>> = Mutex::new(HashMap::new());
    let issued = client.issue(
        adapter,
        WireMint {
            session_id: cfg.session_id,
            path: &cfg.path,
            scopes: &cfg.scopes,
            destination: cfg.destination.as_deref(),
            upstream_lifetime_secs: cfg.upstream_lifetime_secs,
            incarnation_id: cfg.incarnation_id,
            observed_at,
        },
    );
    match issued {
        Ok(WireIssue::Accepted {
            operation_id,
            credential,
            local_expires_at,
            provider_expires_at,
        }) => {
            log(&format!(
                "minted op={} local_expires_at={local_expires_at} provider_expires_at={provider_expires_at}",
                hex(&operation_id)
            ));
            held.lock()
                .unwrap()
                .insert(operation_id, credential.handle.clone());
            // The token itself stays in `credential`, in memory, until exit.
            let _token = credential;
            let lookup = |op: &[u8; 16]| held.lock().unwrap().get(op).cloned();
            let mut expired = expiry == Expiry::Provider;
            while !stop.load(Ordering::SeqCst) {
                if !expired
                    && clock() >= provider_expires_at.saturating_sub(BROKER_EXPIRY_LEAD_SECS)
                {
                    expired = broker_expiry(&client, adapter, &operation_id, &lookup, log);
                }
                match client.carry_out_revocations(adapter, &lookup) {
                    Ok(0) => {}
                    Ok(n) => log(&format!("carried out {n} revocation order(s)")),
                    Err(e) => log(&format!("revocation poll failed: {e:?}")),
                }
                // An adapter that implements no rotation operation reports an
                // order `Unsupported`, and the job fails.
                match RotationCarrier::new(&client, adapter).carry_out() {
                    Ok(0) => {}
                    Ok(n) => log(&format!("carried out {n} rotation order(s)")),
                    Err(e) => log(&format!("rotation poll failed: {e:?}")),
                }
                std::thread::sleep(cfg.poll);
            }
            Outcome::Stopped
        }
        Ok(WireIssue::Rejected { violation, revoke }) => {
            let r = match revoke {
                Some(RevokeOutcome::Confirmed) => "confirmed",
                Some(RevokeOutcome::Pending) => "pending",
                Some(RevokeOutcome::Unsupported) => "unsupported",
                Some(RevokeOutcome::Failed) => "failed",
                Some(RevokeOutcome::Residual) => "residual",
                None => "none",
            };
            log(&format!(
                "rejected by core violation={violation} provider_revoke={r}"
            ));
            Outcome::Rejected
        }
        Ok(WireIssue::NotIssued) => {
            log("the provider issued nothing");
            Outcome::NotIssued
        }
        Ok(WireIssue::Closed { operation_id }) => {
            log(&format!(
                "ambiguous mint reconciled by inspect: no credential, exposure closed op={}",
                hex(&operation_id)
            ));
            Outcome::Reconciled
        }
        Ok(WireIssue::Found {
            operation_id,
            revoke,
            ..
        }) => {
            // The broker exits after this. A revocation that did not confirm
            // stays an order in core with no broker alive to carry it out.
            log(&format!(
                "ambiguous mint reconciled by inspect: credential found op={} provider_revoke={revoke:?}",
                hex(&operation_id)
            ));
            Outcome::Reconciled
        }
        Ok(WireIssue::Unknown { exposure_until }) => {
            log(&format!("outcome unknown, exposure_until={exposure_until}"));
            Outcome::Unknown
        }
        Err(e) => {
            log(&format!("core call failed: {e:?}"));
            Outcome::NotIssued
        }
    }
}

/// The broker's own revocation at the expiry it reported. True once the
/// provider confirmed it, so it is not tried again.
fn broker_expiry(
    client: &ProviderClient,
    adapter: &dyn ProviderAdapter,
    op: &[u8; 16],
    lookup: crate::provider_client::HandleLookup<'_>,
    log: &dyn Fn(&str),
) -> bool {
    let Some(handle) = lookup(op) else {
        return true;
    };
    // Core records the order first, so it accepts the report below. A core
    // that cannot be reached does not stop the revocation at the provider.
    let ordered = client.request_revoke(*op);
    let outcome = adapter.revoke(&handle, op);
    let reported = client.report_revoke(*op, outcome);
    log(&format!(
        "provider expiry reached, revoked by the broker op={} provider_revoke={outcome:?} core_order={} core_report={}",
        hex(op),
        if ordered.is_ok() { "ok" } else { "failed" },
        if reported.is_ok() { "ok" } else { "failed" },
    ));
    outcome == RevokeOutcome::Confirmed
}

/// Serves the orders of `carrier` only, until `stop` is set. It mints
/// nothing. Used by the fixture rotation mode of `ccsd-provider-broker`
/// (feature `test-fixture-rotation-adapter`) and by any adapter that
/// implements the rotation operations. `log` gets secret-free lines only.
pub fn run_rotation_only(
    carrier: &RotationCarrier<'_>,
    poll: Duration,
    log: &dyn Fn(&str),
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::SeqCst) {
        match carrier.carry_out() {
            Ok(0) => {}
            Ok(n) => log(&format!("carried out {n} rotation order(s)")),
            Err(e) => log(&format!("rotation poll failed: {e:?}")),
        }
        std::thread::sleep(poll);
    }
}

/// The fixture App JWT signer. Test-only: a hash over a fixed, public fixture
/// string. It is not a key and proves nothing about RS256. No default build
/// has it (feature `test-fixture-app-signer`).
#[cfg(feature = "test-fixture-app-signer")]
pub mod fixture_signer {
    use sha2::{Digest, Sha256};

    /// The fixture signature of a signing input.
    pub fn fixture_sig(input: &[u8]) -> Vec<u8> {
        let mut h = Sha256::new();
        h.update(b"fixture-app-key");
        h.update(input);
        h.finalize().to_vec()
    }

    pub struct FixtureSigner;

    impl crate::provider_github::AppJwtSigner for FixtureSigner {
        fn sign_rs256(&self, input: &[u8]) -> Option<Vec<u8>> {
            Some(fixture_sig(input))
        }
    }
}
