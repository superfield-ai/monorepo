//! The provider broker's client of core's socket (ADR 0002, wire types 76 to 85).
//!
//! A provider broker process is a separate OS process under its own UID. It
//! asks core to reserve a mint, mints at the provider through a
//! [`ProviderAdapter`], reports a secret-free result and carries out the
//! revocations core orders. Core never sees the credential or the handle:
//! [`ProviderGrant::report`] gives the digest and nothing else goes on the wire.
//!
//! The adapter is the only provider-specific part. A GitHub App, an AWS STS role
//! and a test fixture all go through the same messages.

use std::collections::BTreeSet;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ccsd_protocol::{
    self as p, read_frame, write_frame, Frame, Message, PROVIDER_OUTCOME_AMBIGUOUS,
    PROVIDER_OUTCOME_MINTED, PROVIDER_OUTCOME_NOT_ISSUED,
};
use zeroize::Zeroizing;

use crate::provider::{
    InspectOutcome, InspectReport, ProviderAdapter, ProviderError, ProviderGrant, RevokeOutcome,
    ScopeAssurance,
};

/// Finds the provider handle of a lease by its operation id.
pub type HandleLookup<'a> = &'a dyn Fn(&[u8; 16]) -> Option<Zeroizing<Vec<u8>>>;

/// Why a call to core did not produce what the broker asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// The socket could not be reached or the frame was cut. Nothing was
    /// minted when this comes from `begin`.
    Transport,
    /// Core refused. The text is core's own and holds no secret.
    Refused(String),
    /// A reply of a type this call cannot receive.
    Unexpected,
}

/// What the broker learned from one issuance.
pub enum WireIssue {
    /// Core accepted the report. The credential never left the broker.
    Accepted {
        operation_id: [u8; 16],
        credential: ProviderGrant,
        local_expires_at: u64,
        provider_expires_at: u64,
    },
    /// The provider did not issue.
    NotIssued,
    /// A credential may exist and nobody holds it. `inspect` learned nothing
    /// (it failed, timed out or is unsupported), so the exposure lasts until
    /// `exposure_until`.
    Unknown { exposure_until: u64 },
    /// An ambiguous mint that `inspect` settled: the provider had no
    /// credential, so core closed the exposure.
    Closed { operation_id: [u8; 16] },
    /// An ambiguous mint that `inspect` settled: the provider had issued a
    /// credential. The broker revoked it (`revoke` says how that went) and
    /// keeps the handle so a failed revocation can be retried from core's orders.
    Found {
        operation_id: [u8; 16],
        revoke: RevokeOutcome,
        handle: Zeroizing<Vec<u8>>,
    },
    /// Core rejected the report. The credential was revoked when the provider
    /// could, and `revoke` says how that went.
    Rejected {
        violation: u8,
        revoke: Option<RevokeOutcome>,
    },
}

pub struct ProviderClient {
    pub socket: PathBuf,
    pub timeout: Duration,
}

/// How long `ccsd-ctl` waits for core's reply before it refuses by name
/// (`ccsd/docs/testing-design.md`, "Time bounds under disk stall"). The wait
/// grants nothing: core decides and journals a request whether or not its
/// caller still waits, so a slow disk delays the answer instead of leaving the
/// operator with an outcome nobody read.
pub const CTL_CORE_TIMEOUT: Duration = Duration::from_secs(60);

/// The reservation a broker asks for.
pub struct WireMint<'a> {
    pub session_id: [u8; 16],
    pub path: &'a str,
    pub scopes: &'a BTreeSet<String>,
    pub destination: Option<&'a str>,
    pub upstream_lifetime_secs: u64,
    pub incarnation_id: [u8; 16],
    pub observed_at: u64,
}

impl ProviderClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            timeout: Duration::from_secs(10),
        }
    }

    /// The client of an operator's command, `ccsd-ctl`: it waits
    /// [`CTL_CORE_TIMEOUT`]. A broker keeps the shorter wait of [`Self::new`].
    pub fn operator(socket: impl Into<PathBuf>) -> Self {
        Self {
            timeout: CTL_CORE_TIMEOUT,
            ..Self::new(socket)
        }
    }

    pub fn call(&self, message: Message) -> Result<Message, WireError> {
        let (op, started) = (message.message_type(), Instant::now());
        let out = self.exchange(message);
        let answered = !matches!(out, Err(WireError::Transport));
        crate::bound_timing::record("core-client", op, started, answered);
        out
    }

    fn exchange(&self, message: Message) -> Result<Message, WireError> {
        let mut s = UnixStream::connect(&self.socket).map_err(|_| WireError::Transport)?;
        s.set_read_timeout(Some(self.timeout))
            .and_then(|_| s.set_write_timeout(Some(self.timeout)))
            .map_err(|_| WireError::Transport)?;
        write_frame(
            &mut s,
            &Frame {
                request_id: [7; 16],
                message,
            },
        )
        .map_err(|_| WireError::Transport)?;
        let reply = read_frame(&mut s).map_err(|_| WireError::Transport)?;
        match reply.message {
            Message::RuntimeRefused { reason, .. } => Err(WireError::Refused(reason)),
            Message::Error(code) => Err(WireError::Refused(format!("{code:?}"))),
            m => Ok(m),
        }
    }

    /// Reserves, mints through `adapter`, reports and, if core rejects, revokes.
    pub fn issue(
        &self,
        adapter: &dyn ProviderAdapter,
        m: WireMint<'_>,
    ) -> Result<WireIssue, WireError> {
        let reply = self.call(Message::ProviderMint {
            session_id: m.session_id,
            path: m.path.to_string(),
            scopes: m.scopes.iter().cloned().collect(),
            destination: m.destination.unwrap_or("").to_string(),
            upstream_lifetime_secs: m.upstream_lifetime_secs,
            incarnation_id: m.incarnation_id,
            observed_at: m.observed_at,
        })?;
        let Message::ProviderMintIntent {
            operation_id,
            session_id,
            identity,
            path,
            scopes,
            requested_upstream_secs,
            issued_at,
            deadline,
        } = reply
        else {
            return Err(WireError::Unexpected);
        };
        let intent = crate::provider::MintIntent {
            operation_id,
            session_id,
            identity,
            path,
            scopes: scopes.into_iter().collect(),
            requested_upstream_secs,
            issued_at,
            deadline,
        };
        let complete = |outcome: u8, grant: Option<&ProviderGrant>| {
            let r = grant.map(ProviderGrant::report);
            self.call(Message::ProviderMintComplete {
                operation_id,
                outcome,
                granted_scopes: r
                    .as_ref()
                    .map(|r| r.granted_scopes.iter().cloned().collect())
                    .unwrap_or_default(),
                provider_expires_at: r.as_ref().map_or(0, |r| r.provider_expires_at),
                handle_digest: r.as_ref().map_or([0; 32], |r| r.handle_digest),
                scope_assurance: match r.as_ref().map(|r| r.scope_assurance) {
                    Some(ScopeAssurance::Unverified) => p::PROVIDER_ASSURANCE_UNVERIFIED,
                    _ => p::PROVIDER_ASSURANCE_VERIFIED,
                },
            })
        };
        let grant = match adapter.mint(&intent) {
            Ok(g) => g,
            Err(e) => {
                let outcome = match e {
                    ProviderError::NotIssued => PROVIDER_OUTCOME_NOT_ISSUED,
                    ProviderError::Ambiguous => PROVIDER_OUTCOME_AMBIGUOUS,
                };
                return match complete(outcome, None)? {
                    Message::ProviderMintVerdict {
                        kind: p::PROVIDER_VERDICT_UNKNOWN,
                        exposure_until,
                        ..
                    } => Ok(self.reconcile(adapter, operation_id, exposure_until)),
                    Message::ProviderMintVerdict { .. } => Ok(WireIssue::NotIssued),
                    _ => Err(WireError::Unexpected),
                };
            }
        };
        match complete(PROVIDER_OUTCOME_MINTED, Some(&grant)) {
            Ok(Message::ProviderMintVerdict {
                kind: p::PROVIDER_VERDICT_ACCEPTED,
                local_expires_at,
                provider_expires_at,
                ..
            }) => Ok(WireIssue::Accepted {
                operation_id,
                credential: grant,
                local_expires_at,
                provider_expires_at,
            }),
            Ok(Message::ProviderMintVerdict {
                kind: p::PROVIDER_VERDICT_REJECTED,
                violation,
                revoke_required,
                ..
            }) => {
                let revoke = (!grant.handle.is_empty()).then(|| {
                    let o = adapter.revoke(&grant.handle, &operation_id);
                    if revoke_required {
                        let _ = self.report_revoke(operation_id, o);
                    }
                    o
                });
                Ok(WireIssue::Rejected { violation, revoke })
            }
            Ok(Message::ProviderMintVerdict { .. }) => Ok(WireIssue::NotIssued),
            Ok(_) => Err(WireError::Unexpected),
            Err(e) => {
                // Core recorded nothing: the credential is unusable to us.
                let _ = adapter.revoke(&grant.handle, &operation_id);
                Err(e)
            }
        }
    }

    /// Asks the provider what an ambiguous mint left (`inspect`) and reports
    /// it. A credential found is revoked at the provider, whatever core says,
    /// because nobody else holds it. Anything that learns nothing leaves the
    /// lease `Unknown` in core until its deadline.
    fn reconcile(
        &self,
        adapter: &dyn ProviderAdapter,
        operation_id: [u8; 16],
        exposure_until: u64,
    ) -> WireIssue {
        let unknown = WireIssue::Unknown { exposure_until };
        let found = adapter.inspect(&operation_id);
        let Some(report) = found.report() else {
            return unknown;
        };
        let (outcome, digest, expires) = match report {
            InspectReport::Issued {
                handle_digest,
                provider_expires_at,
            } => (
                p::PROVIDER_INSPECT_ISSUED,
                handle_digest,
                provider_expires_at,
            ),
            _ => (p::PROVIDER_INSPECT_NOT_ISSUED, [0; 32], 0),
        };
        let verdict = self.call(Message::ProviderInspectReport {
            operation_id,
            outcome,
            handle_digest: digest,
            provider_expires_at: expires,
        });
        let InspectOutcome::Issued { handle, .. } = found else {
            return match verdict {
                Ok(Message::ProviderInspectVerdict {
                    kind: p::PROVIDER_INSPECT_VERDICT_CLOSED,
                    ..
                }) => WireIssue::Closed { operation_id },
                _ => unknown,
            };
        };
        match verdict {
            Ok(Message::ProviderInspectVerdict {
                kind: p::PROVIDER_INSPECT_VERDICT_REVOKE,
                ..
            }) => {
                let o = adapter.revoke(&handle, &operation_id);
                let _ = self.report_revoke(operation_id, o);
                WireIssue::Found {
                    operation_id,
                    revoke: o,
                    handle,
                }
            }
            Ok(Message::ProviderInspectVerdict {
                kind: p::PROVIDER_INSPECT_VERDICT_CLOSED,
                ..
            }) => WireIssue::Closed { operation_id },
            Ok(Message::ProviderInspectVerdict { exposure_until, .. }) => {
                WireIssue::Unknown { exposure_until }
            }
            // Core recorded nothing. The credential exists and nobody holds it.
            _ => {
                let _ = adapter.revoke(&handle, &operation_id);
                unknown
            }
        }
    }

    pub fn report_revoke(
        &self,
        operation_id: [u8; 16],
        outcome: RevokeOutcome,
    ) -> Result<(), WireError> {
        let code = match outcome {
            RevokeOutcome::Confirmed => p::PROVIDER_REVOKE_CONFIRMED,
            RevokeOutcome::Pending => p::PROVIDER_REVOKE_PENDING,
            RevokeOutcome::Unsupported => p::PROVIDER_REVOKE_UNSUPPORTED,
            RevokeOutcome::Failed => p::PROVIDER_REVOKE_FAILED,
            RevokeOutcome::Residual => p::PROVIDER_REVOKE_RESIDUAL,
        };
        match self.call(Message::ProviderRevokeReport {
            operation_id,
            outcome: code,
        })? {
            Message::ControlOk => Ok(()),
            _ => Err(WireError::Unexpected),
        }
    }

    /// Asks core for this broker's orders and carries each out. `handle_of`
    /// finds the provider handle by the order's operation id: the broker, not
    /// core, holds handles. Returns how many orders it reported.
    pub fn carry_out_revocations(
        &self,
        adapter: &dyn ProviderAdapter,
        handle_of: HandleLookup<'_>,
    ) -> Result<usize, WireError> {
        let Message::ProviderRevokeOrders { orders } =
            self.call(Message::ProviderRevokeOrdersRequest)?
        else {
            return Err(WireError::Unexpected);
        };
        let mut done = 0;
        for o in orders {
            let outcome = match handle_of(&o.operation_id) {
                Some(h) if crate::provider::handle_digest(&h) == o.handle_digest => {
                    adapter.revoke(&h, &o.operation_id)
                }
                // A handle the broker no longer holds cannot be revoked here.
                _ => RevokeOutcome::Failed,
            };
            self.report_revoke(o.operation_id, outcome)?;
            done += 1;
        }
        Ok(done)
    }

    /// Asks for an individual revocation.
    pub fn request_revoke(&self, operation_id: [u8; 16]) -> Result<(), WireError> {
        match self.call(Message::ProviderRevokeRequest { operation_id })? {
            Message::ControlOk => Ok(()),
            _ => Err(WireError::Unexpected),
        }
    }

    /// The caller's leases with provider and local expiry.
    pub fn leases(&self) -> Result<Vec<p::ProviderLeaseWire>, WireError> {
        match self.call(Message::ProviderLeasesRequest)? {
            Message::ProviderLeases { leases } => Ok(leases),
            _ => Err(WireError::Unexpected),
        }
    }
}

/// Renders one lease the way an operator reads it: the provider's own expiry
/// beside the local one, and a named warning when a copy outlives revocation.
/// The App JWT signer of a provider broker: it asks core to sign over core's
/// socket (wire types 98 and 99, ADR 0002), so the broker process never holds
/// the App private key. It sends only the signing input and gets only a
/// signature. A refusal, a closed socket and a reply of any other kind all
/// give `None`, so the adapter issues nothing.
pub struct CoreAppSigner {
    client: ProviderClient,
    path: String,
}

impl CoreAppSigner {
    /// `path` is the vault path of the App key entry core holds.
    pub fn new(socket: impl Into<PathBuf>, timeout: Duration, path: impl Into<String>) -> Self {
        let mut client = ProviderClient::new(socket);
        client.timeout = timeout;
        Self {
            client,
            path: path.into(),
        }
    }
}

impl crate::provider_github::AppJwtSigner for CoreAppSigner {
    fn sign_rs256(&self, signing_input: &[u8]) -> Option<Vec<u8>> {
        match self.client.call(Message::AppJwtSign {
            path: self.path.clone(),
            signing_input: signing_input.to_vec(),
        }) {
            Ok(Message::AppJwtSignature { signature }) => Some(signature),
            _ => None,
        }
    }
}

pub fn display_lease(l: &p::ProviderLeaseWire) -> String {
    let state = match l.state {
        p::PROVIDER_LEASE_MINTING => "minting",
        p::PROVIDER_LEASE_ACCEPTED => "active",
        p::PROVIDER_LEASE_REJECTED => "rejected",
        p::PROVIDER_LEASE_NOT_ISSUED => "not-issued",
        p::PROVIDER_LEASE_UNKNOWN => "unknown",
        _ => "?",
    };
    let revoke = match l.revoke {
        p::PROVIDER_LEASE_REVOKE_NONE => "none",
        p::PROVIDER_LEASE_REVOKE_ORDERED => "ordered",
        p::PROVIDER_LEASE_REVOKE_CONFIRMED => "confirmed",
        p::PROVIDER_LEASE_REVOKE_PENDING => "pending",
        p::PROVIDER_LEASE_REVOKE_UNSUPPORTED => "unsupported",
        p::PROVIDER_LEASE_REVOKE_FAILED => "failed",
        _ => "?",
    };
    let provider = if l.provider_expires_at == 0 {
        "none".to_string()
    } else {
        l.provider_expires_at.to_string()
    };
    let mut out = format!(
        "lease {} state={state} local_expires_at={} provider_expires_at={provider} revoke={revoke}",
        hex(&l.operation_id),
        l.local_expires_at
    );
    if l.non_revocable_copy {
        out.push_str(" non_revocable_copy=true");
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
