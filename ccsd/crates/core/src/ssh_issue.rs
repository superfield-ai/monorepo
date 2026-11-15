//! The typed SSH issuance adapter (ADR 0017, feature `ccsd-m6-ssh-adapter`).
//!
//! [`SshIssueAdapter`] is a [`ProviderAdapter`] that issues an ephemeral
//! Ed25519 key and a short-lived OpenSSH user certificate for exactly one
//! configured target and one principal. The consuming process receives the
//! private key, so every issuance is the weak path of ADR 0008
//! ([`SshIssued::weak_path`], audit outcome [`OUTCOME_ALLOWED_WEAK_PATH`]).
//!
//! Revocation is two controls and this file never merges them:
//!
//! * [`SshIssueAdapter::deny_new_auth`] (also the trait's `revoke`) publishes
//!   a key revocation list naming the certificate. It claims only that new
//!   authentication is denied, and only for a server that reads that list.
//! * Only a session CCSD itself started ([`crate::ssh_session::SshSession`])
//!   can be closed, and then only locally. [`SshRevokeReport`] carries both.
//!
//! Not proven by anything in this file: a vault-held CA key, a real host,
//! remote termination of any session, KRL recovery after a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair};
use zeroize::Zeroizing;

use crate::audit::OUTCOME_ALLOWED_WEAK_PATH;
use crate::provider::{
    handle_digest, InspectOutcome, MintIntent, ProviderAdapter, ProviderCapabilities,
    ProviderError, ProviderGrant, RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::ssh_cert::{
    build_cert, build_krl, cert_line, openssh_private_key, parse_cert, CaSigner, CertSpec, KEY_TYPE,
};

/// Every issued certificate's key id starts with this.
pub const KEY_ID_PREFIX: &str = "ccsd-";
const HANDLE_PREFIX: &str = "ssh-cert:";

/// One approved destination. A scope names exactly one of these.
#[derive(Clone, Debug)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    /// The OS account the client logs in as.
    pub account: String,
    /// The one certificate principal the server lists for that account.
    pub principal: String,
    /// The pinned host public key, `ssh-ed25519 <base64>`.
    pub host_key: String,
    /// Optional `source-address` critical option, a CIDR list.
    pub source_address: Option<String>,
    pub permit_pty: bool,
}

/// Where the revocation list goes, and where it can be read back from.
pub trait KrlSink: Send + Sync {
    /// Replaces the published list. False when it could not be written.
    fn publish(&self, krl: &[u8]) -> bool;
    /// The list as a server would read it now.
    fn current(&self) -> Option<Vec<u8>>;
}

/// Test-only: break one property to show the matching test catches it.
#[cfg(feature = "test-defeat-ssh-issue")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// `issue_as` accepts any principal.
    AnyPrincipal,
    /// `deny_new_auth` never publishes and still answers `Confirmed`.
    SkipPublishAndConfirm,
    /// The report claims the session ended without closing anything.
    ClaimTerminated,
}

/// What the adapter is configured with. Nothing here is a secret.
#[derive(Clone)]
pub struct SshConfig {
    /// `scope -> target`. One adapter holds one CA, so one environment.
    pub targets: BTreeMap<String, SshTarget>,
    pub min_lifetime_secs: u64,
    pub max_lifetime_secs: u64,
    #[cfg(feature = "test-defeat-ssh-issue")]
    pub defeat: Defeat,
}

fn plain(s: &str, extra: &[char]) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

impl SshConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.targets.is_empty() {
            return Err("no scope is mapped to a target".into());
        }
        for (scope, t) in &self.targets {
            if scope.is_empty()
                || !plain(&t.host, &['.', '-', ':'])
                || t.port == 0
                || !plain(&t.account, &['_', '-', '.'])
                || !plain(&t.principal, &['_', '-', '.'])
                || host_key_blob(&t.host_key).is_none()
            {
                return Err("a target is not a plain host, account, principal and host key".into());
            }
        }
        if self.min_lifetime_secs == 0 || self.min_lifetime_secs > self.max_lifetime_secs {
            return Err("the lifetime bounds are not a positive range".into());
        }
        Ok(())
    }
}

fn host_key_blob(line: &str) -> Option<Vec<u8>> {
    let mut it = line.split_whitespace();
    if it.next()? != KEY_TYPE || it.next().is_none() {
        return None;
    }
    let blob = STANDARD.decode(line.split_whitespace().nth(1)?).ok()?;
    (blob.len() == 4 + KEY_TYPE.len() + 4 + 32).then_some(blob)
}

/// One issuance: the grant core validates, and what the consumer needs.
pub struct SshIssued {
    pub grant: ProviderGrant,
    /// The consuming process receives the private key: always true.
    pub weak_path: bool,
    pub target: SshTarget,
    /// The one `known_hosts` line a strict client must use.
    pub known_hosts: String,
    pub key_id: String,
}

impl SshIssued {
    /// The audit outcome core records for this delivery.
    pub fn audit_outcome(&self) -> u16 {
        OUTCOME_ALLOWED_WEAK_PATH
    }
}

/// The grant secret is the private key file, a NUL, and the certificate line.
pub fn split_secret(secret: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = secret.iter().position(|b| *b == 0)?;
    Some((&secret[..at], &secret[at + 1..]))
}

/// What the report says about the open session after a revoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// CCSD did not start the session. Nothing was done to it and it may stay open.
    NotOwned,
    /// CCSD started the session and killed its own client process. The
    /// server's side is not claimed.
    ClosedLocally,
    /// CCSD owns the session and could not close it.
    CloseFailed,
}

/// The two facts of a revoke, never one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshRevokeReport {
    /// `Confirmed` means only that a published list names the certificate.
    pub new_auth: RevokeOutcome,
    pub session: SessionState,
    /// True only when a server-side control ended the session. No such
    /// control is built, so this is always false.
    pub remote_terminated: bool,
}

impl SshRevokeReport {
    /// The plain-words claim a caller may show an operator.
    pub fn claim(&self) -> &'static str {
        match (self.new_auth, self.session) {
            (RevokeOutcome::Confirmed, SessionState::NotOwned) => {
                "new authentication denied; open session not terminated"
            }
            (RevokeOutcome::Confirmed, SessionState::ClosedLocally) => {
                "new authentication denied; local client closed; remote end not proven"
            }
            (RevokeOutcome::Confirmed, SessionState::CloseFailed) => {
                "new authentication denied; session could not be closed"
            }
            _ => "revocation not confirmed; session state unknown",
        }
    }
}

struct Krl {
    revoked: BTreeSet<String>,
    version: u64,
}

/// The adapter. One per CA and environment.
pub struct SshIssueAdapter<C: CaSigner, K: KrlSink> {
    cfg: SshConfig,
    ca: C,
    sink: K,
    krl: Mutex<Krl>,
}

impl<C: CaSigner, K: KrlSink> SshIssueAdapter<C, K> {
    pub fn new(cfg: SshConfig, ca: C, sink: K) -> Result<Self, String> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            ca,
            sink,
            krl: Mutex::new(Krl {
                revoked: BTreeSet::new(),
                version: 0,
            }),
        })
    }

    /// Issues for the scope's own principal.
    pub fn issue(&self, i: &MintIntent) -> Result<SshIssued, ProviderError> {
        self.issue_as(i, None)
    }

    /// Issues, refusing a principal that is not the target's.
    pub fn issue_as(
        &self,
        i: &MintIntent,
        principal: Option<&str>,
    ) -> Result<SshIssued, ProviderError> {
        let lifetime = i.requested_upstream_secs;
        if i.scopes.len() != 1
            || lifetime < self.cfg.min_lifetime_secs
            || lifetime > self.cfg.max_lifetime_secs
        {
            return Err(ProviderError::NotIssued);
        }
        let scope = i.scopes.iter().next().ok_or(ProviderError::NotIssued)?;
        let target = self
            .cfg
            .targets
            .get(scope)
            .ok_or(ProviderError::NotIssued)?;
        #[cfg(feature = "test-defeat-ssh-issue")]
        let any = self.cfg.defeat == Defeat::AnyPrincipal;
        #[cfg(not(feature = "test-defeat-ssh-issue"))]
        let any = false;
        let signed_principal = match principal {
            None => target.principal.as_str(),
            Some(p) if p == target.principal || any => p,
            Some(_) => return Err(ProviderError::NotIssued),
        };
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed).map_err(|_| ProviderError::NotIssued)?;
        let pair =
            Ed25519KeyPair::from_seed_unchecked(&*seed).map_err(|_| ProviderError::NotIssued)?;
        let mut pk = [0u8; 32];
        pk.copy_from_slice(pair.public_key().as_ref());
        let key_id = format!("{KEY_ID_PREFIX}{}", hex(&i.operation_id));
        let serial = u64::from_be_bytes(i.operation_id[..8].try_into().unwrap_or([0; 8]));
        let valid_before = i.issued_at.saturating_add(lifetime);
        let spec = CertSpec {
            user_pk: &pk,
            serial,
            key_id: &key_id,
            principal: signed_principal,
            valid_after: i.issued_at,
            valid_before,
            source_address: target.source_address.as_deref(),
            permit_pty: target.permit_pty,
        };
        let blob = build_cert(&spec, &self.ca).ok_or(ProviderError::NotIssued)?;
        // Assurance is a read of what was signed, never of what was meant.
        let ok = parse_cert(&blob).is_some_and(|p| {
            p.user_pk == pk
                && p.serial == serial
                && p.key_id == key_id
                && p.principals == [signed_principal]
                && p.valid_after == i.issued_at
                && p.valid_before == valid_before
                && p.ca_blob == self.ca.public_blob()
                && p.critical_names.len() == usize::from(target.source_address.is_some())
                && p.extension_names.len() == usize::from(target.permit_pty)
        });
        if !ok {
            return Err(ProviderError::NotIssued);
        }
        let mut secret = Zeroizing::new(openssh_private_key(&seed, &pk).to_vec());
        secret.push(0);
        secret.extend_from_slice(cert_line(&blob, &key_id).as_bytes());
        let host = if target.port == 22 {
            target.host.clone()
        } else {
            format!("[{}]:{}", target.host, target.port)
        };
        Ok(SshIssued {
            grant: ProviderGrant {
                secret,
                handle: Zeroizing::new(format!("{HANDLE_PREFIX}{key_id}").into_bytes()),
                granted_scopes: i.scopes.clone(),
                provider_expires_at: valid_before,
                scope_assurance: ScopeAssurance::Verified,
            },
            weak_path: true,
            target: target.clone(),
            known_hosts: format!("{host} {}\n", target.host_key),
            key_id,
        })
    }

    /// Denies NEW authentication with the certificate. Claims nothing about
    /// an open session: `Confirmed` means the published list names it.
    pub fn deny_new_auth(&self, handle: &[u8]) -> RevokeOutcome {
        let Some(key_id) = key_id_of(handle) else {
            return RevokeOutcome::Failed;
        };
        let Ok(mut k) = self.krl.lock() else {
            return RevokeOutcome::Failed;
        };
        let mut next: BTreeSet<String> = k.revoked.clone();
        next.insert(key_id);
        let version = k.version + 1;
        let krl = build_krl(&self.ca.public_blob(), &next, version, now_secs());
        #[cfg(feature = "test-defeat-ssh-issue")]
        if self.cfg.defeat == Defeat::SkipPublishAndConfirm {
            return RevokeOutcome::Confirmed;
        }
        if !self.sink.publish(&krl) {
            return RevokeOutcome::Pending;
        }
        // The claim is a read of what the server would read.
        if self.sink.current().as_deref() != Some(krl.as_slice()) {
            return RevokeOutcome::Failed;
        }
        k.revoked = next;
        k.version = version;
        RevokeOutcome::Confirmed
    }

    /// Revokes and says what is and is not known about an owned session.
    /// `close_owned` closes the session CCSD started, if any, and returns
    /// whether that worked.
    pub fn revoke_report(
        &self,
        handle: &[u8],
        close_owned: Option<&mut dyn FnMut() -> bool>,
    ) -> SshRevokeReport {
        let new_auth = self.deny_new_auth(handle);
        let session = match close_owned {
            None => SessionState::NotOwned,
            Some(close) => {
                if close() {
                    SessionState::ClosedLocally
                } else {
                    SessionState::CloseFailed
                }
            }
        };
        #[cfg(feature = "test-defeat-ssh-issue")]
        if self.cfg.defeat == Defeat::ClaimTerminated {
            return SshRevokeReport {
                new_auth,
                session: SessionState::ClosedLocally,
                remote_terminated: true,
            };
        }
        SshRevokeReport {
            new_auth,
            session,
            remote_terminated: false,
        }
    }

    /// The digest core records for an issued handle.
    pub fn handle_digest_of(key_id: &str) -> [u8; 32] {
        handle_digest(format!("{HANDLE_PREFIX}{key_id}").as_bytes())
    }

    /// The CA public key blob, for a server's trust list and a KRL check.
    pub fn ca_public_blob(&self) -> Vec<u8> {
        self.ca.public_blob()
    }
}

impl<C: CaSigner, K: KrlSink> ProviderAdapter for SshIssueAdapter<C, K> {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(ProviderCapabilities {
            scopes: self.cfg.targets.keys().cloned().collect(),
            min_lifetime_secs: self.cfg.min_lifetime_secs,
            max_lifetime_secs: self.cfg.max_lifetime_secs,
            revocation: RevocationMode::Supported,
        })
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        self.issue(intent).map(|d| d.grant)
    }

    /// Denial of new authentication only. See the module comment.
    fn revoke(&self, handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        self.deny_new_auth(handle)
    }

    /// Signing is local and leaves nothing on a server to find.
    fn inspect(&self, _operation_id: &[u8; 16]) -> InspectOutcome {
        InspectOutcome::Unknown
    }
}

/// The issued key id a handle names. Anything else is refused.
fn key_id_of(handle: &[u8]) -> Option<String> {
    let id = std::str::from_utf8(handle)
        .ok()?
        .strip_prefix(HANDLE_PREFIX)?;
    let hexpart = id.strip_prefix(KEY_ID_PREFIX)?;
    (hexpart.len() == 32 && hexpart.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_must_name_an_issued_certificate() {
        let id = format!("ccsd-{}", "ab".repeat(16));
        assert_eq!(
            key_id_of(format!("ssh-cert:{id}").as_bytes()).as_deref(),
            Some(id.as_str())
        );
        assert_eq!(key_id_of(b"ssh-cert:root"), None);
        assert_eq!(key_id_of(format!("pg-issued:{id}").as_bytes()), None);
        assert_eq!(key_id_of(b"ssh-cert:ccsd-zz"), None);
    }

    #[test]
    fn the_secret_splits_at_the_first_nul() {
        assert_eq!(
            split_secret(b"key\0cert x"),
            Some((&b"key"[..], &b"cert x"[..]))
        );
        assert_eq!(split_secret(b"nokey"), None);
    }
}
