//! The GitHub App provider broker as a process body (ADR 0002, ADR 0008).
//!
//! `bin/ccsd-provider-broker.rs` reads its config and calls [`run`]. The body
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
//! Honest scope. Built and proven against the FIXTURE GitHub App server only
//! (`tests/provider_broker_process.rs`). No real GitHub host, App, key or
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

use crate::provider::RevokeOutcome;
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

/// Mints once, then serves revocation orders until `stop` is set. `log` gets
/// secret-free lines only.
pub fn run<S: AppJwtSigner>(
    cfg: BrokerConfig,
    signer: S,
    log: &dyn Fn(&str),
    stop: &AtomicBool,
) -> Outcome {
    let clock = system_clock();
    let observed_at = clock();
    let gh = GithubApp {
        app_id: cfg.app_id,
        installation_id: cfg.installation_id,
        transport: TlsTransport {
            addr: cfg.api_addr,
            server_name: cfg.api_name.clone(),
            roots: cfg.roots,
        },
        signer,
        clock,
        scopes: cfg.allowed_scopes,
    };
    let mut client = ProviderClient::new(&cfg.core_socket);
    client.timeout = cfg.core_timeout;
    let held: Mutex<HashMap<[u8; 16], Zeroizing<Vec<u8>>>> = Mutex::new(HashMap::new());
    let issued = client.issue(
        &gh,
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
            while !stop.load(Ordering::SeqCst) {
                match client.carry_out_revocations(&gh, &lookup) {
                    Ok(0) => {}
                    Ok(n) => log(&format!("carried out {n} revocation order(s)")),
                    Err(e) => log(&format!("revocation poll failed: {e:?}")),
                }
                // The GitHub App adapter implements no rotation operation, so
                // an order for it is reported `Unsupported` and the job fails.
                match RotationCarrier::new(&client, &gh).carry_out() {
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
