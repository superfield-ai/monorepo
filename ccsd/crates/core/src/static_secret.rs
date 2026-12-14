//! Named static secrets released to the peer that consumes them (ADR 0012).
//!
//! Owner decision, 6 November 2026: "passwords always come from credential
//! managers. ccsd is our inhouse one." A database role password therefore
//! reaches its workload from core over the local socket, never from a file, a
//! mount or an environment variable the app sets. The one environment path is
//! the lower-security opt-in in `env_release.rs`, which CCSD sets itself at
//! activation. A child of [`crate::runtime`], so it shares the
//! runtime's single mutex, journal writer and vault.
//!
//! Rules, all fail closed:
//!
//! * Only a configured administrator stores a static secret. It is held for
//!   one owner UID, at Tier 0, under the reserved provider identity
//!   [`STATIC_RELEASE_PROVIDER`], in the encrypted vault (per-version DEK,
//!   XChaCha20-Poly1305, software-sealed development KEK, ADR 0005). The
//!   store commit is journaled and audited before the vault file is installed.
//! * A release names only a path. The peer is the kernel UID of the connected
//!   socket, never a field of the request. The active version reaches the peer
//!   only when the peer owns the entry and typed policy has an `Allow` rule
//!   selecting action `Release`, that UID, that exact path and Tier 0, whose
//!   constraints admit the `socket-release` delivery mode. Another owner's
//!   secret and a missing one give the same answer, `unknown secret`.
//! * A `Team` policy names the mode (ADR 0012 "Tier and exposure"): a
//!   `Development` policy admits `socket-release` where `delivery_modes` is
//!   unbounded. A `Team` policy releases only when an applicable `Allow` rule
//!   itself names `socket-release`, and otherwise refuses
//!   `Policy(DeliveryMode)` before the value is opened. Under both modes the
//!   release is the Tier 0 weak path of ADR 0008. An app's first administrator
//!   takes the hash release instead (`password_hash.rs`), whose plaintext
//!   never leaves core.
//! * The release is journaled and audited (`weak_path`) before the value is
//!   decrypted. A refusal is audited too. Each record binds the digest of the
//!   secret's name, never the value.
//! * Core never writes the value to a file, the environment or a log line.
//!   [`ReleasedSecret`] has no `Debug` output of the value and zeroizes on drop.
//!
//! Not implemented: a typed database broker that keeps the password out of the
//! consuming process (architecture section 8), Tier 1 release, rotation
//! (ADR 0007) and a per-release rate budget.

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;
use crate::audit::OUTCOME_ALLOWED_WEAK_PATH;
use crate::journal::VAULT_IMPORT;
use crate::policy::{names_socket_release, DeliveryMode, Mode};

/// Reserved provider identity of a vault entry that may be released to its
/// consuming peer. `import_secret` refuses it, so only
/// [`Runtime::store_static_secret`] creates such an entry, and broker release
/// never serves one.
pub const STATIC_RELEASE_PROVIDER: &str = "ccsd-static-release";

/// The only tier a released static secret has. ADR 0008 keeps delivery of a
/// static secret's plaintext to a consuming process as the Tier 0 weak path.
const STATIC_TIER: u8 = 0;

/// Domain of the name digest an audit record carries.
const NAME_DOMAIN: &[u8] = b"ccsd-secret-name-v1\0";

/// SHA-256 of the domain and the secret's path. An audit record binds this,
/// so a verifier who knows the name can check it and the value is never there.
pub fn secret_name_digest(path: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(NAME_DOMAIN);
    h.update(path.as_bytes());
    h.finalize().into()
}

/// A static secret released to its consuming peer. Not `Clone`, no `Debug`
/// output of the value, zeroized on drop.
pub struct ReleasedSecret {
    pub path: String,
    pub version: u64,
    value: Zeroizing<Vec<u8>>,
}

impl ReleasedSecret {
    pub fn expose(&self) -> &[u8] {
        &self.value
    }
}

impl std::fmt::Debug for ReleasedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleasedSecret")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// The reason a refused release names on the wire. It never holds the value
/// and does not repeat the path.
pub fn release_refusal_reason(r: &Refusal) -> String {
    match r {
        Refusal::Vault(VaultFault::NoSuchSecret) => "unknown secret".to_string(),
        Refusal::Policy(d) => format!("unauthorized peer: policy {d:?}"),
        Refusal::NoPolicy => "unauthorized peer: no policy applied".to_string(),
        Refusal::Unauthorized => "unauthorized peer".to_string(),
        Refusal::Denied => "denied: a standing denial covers the peer or the store".to_string(),
        other => format!("{other:?}"),
    }
}

impl Inner {
    /// Audits a refused release with the name digest, then returns the refusal.
    fn refuse_release<T>(
        &mut self,
        uid: u32,
        digest: [u8; 32],
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::SecretRelease,
            [0; 16],
            epoch,
            refusal_code(&why),
        )
        .with_detail(digest);
        let t = (self.cfg.clock)().max(self.high_water);
        self.audit(Event::AuditOnly { time: t }, meta)?;
        Err(why)
    }
}

impl Runtime {
    /// Stores `value` as a new version of the static secret `path`, held for
    /// the workload UID `owner_uid` that will consume it. Administrators only.
    /// The previous version, if any, is crypto-erased in the same commit.
    /// Returns the version.
    pub fn store_static_secret(
        &self,
        uid: u32,
        owner_uid: u32,
        path: &str,
        value: Zeroizing<Vec<u8>>,
    ) -> Result<u64, Refusal> {
        let mut g = self.guard()?;
        g.require_admin(uid)?;
        g.require_normal()?;
        if g.denied_store_wide() {
            return Err(Refusal::Denied);
        }
        g.vault_ready()?;
        let now = g.now()?;
        // A path already used for a broker's root keeps that meaning.
        let other_kind = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .is_some_and(|e| e.provider != STATIC_RELEASE_PROVIDER);
        if other_kind {
            return Err(Refusal::Vault(VaultFault::BadName));
        }
        // A synced path takes its value from its source (ADR 0041). Once it is
        // retired here, a local store takes it over and its provenance goes.
        let synced = g
            .vault
            .as_ref()
            .expect("checked")
            .provenance
            .get(path)
            .cloned();
        if synced.as_ref().is_some_and(|p| !p.retired) {
            return Err(Refusal::Sync(SyncFault::SyncedPathLocalStore));
        }
        let (mut next, version) = {
            let seal = g.seal.as_ref().expect("checked");
            g.vault
                .as_ref()
                .expect("checked")
                .with_import(
                    seal,
                    owner_uid,
                    path,
                    STATIC_TIER,
                    STATIC_RELEASE_PROVIDER,
                    &value,
                    now,
                )
                .map_err(Refusal::Vault)?
        };
        if synced.is_some() {
            next.provenance.remove(path);
        }
        g.commit_vault_detail(
            next,
            VAULT_IMPORT,
            AuditAction::SecretStore,
            uid,
            OUTCOME_ALLOWED,
            now,
            secret_name_digest(path),
        )?;
        Ok(version)
    }

    /// Releases the active version of the static secret `path` to `peer_uid`,
    /// the kernel UID of the connected socket peer.
    ///
    /// Checked before any decryption: the store is normal and the vault ready;
    /// no denial covers the peer or the store; the entry exists, is a static
    /// secret and is owned by the peer; typed policy allows action `Release`
    /// for the peer, the exact path and Tier 0 with the `socket-release`
    /// delivery mode, which under a `Team` policy an `Allow` rule must name.
    /// The release is journaled and audited before the value is opened.
    /// Identity assurance is 0, as for every local peer.
    pub fn release_static_secret(
        &self,
        peer_uid: u32,
        path: &str,
    ) -> Result<ReleasedSecret, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let digest = secret_name_digest(path);
        // No secret leaves the vault while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse_release(peer_uid, digest, r);
        }
        g.vault_ready()?;
        let now = match g.now() {
            Ok(t) => t,
            Err(r) => return g.refuse_release(peer_uid, digest, r),
        };
        if g.is_denied(&Scope::Principal(peer_uid)) || g.is_denied(&Scope::Store) {
            return g.refuse_release(peer_uid, digest, Refusal::Denied);
        }
        let v = g.vault.as_ref().expect("checked");
        // After a restore a synced entry is held until one sync confirms it at
        // this incarnation, so a value retired at its source after the backup
        // is not served (ADR 0041).
        #[cfg(test)]
        let defeat_hold = g.cfg.defeat_sync_restore_hold;
        #[cfg(not(test))]
        let defeat_hold = false;
        let held = !defeat_hold
            && v.provenance
                .get(path)
                .is_some_and(|p| p.synced_incarnation != v.incarnation);
        let found = v
            .latest_active(path)
            .filter(|_| !held)
            .map(|e| (e.owner_uid, e.tier, e.version, e.provider.clone()));
        // A missing secret, a broker's root and another owner's secret look
        // the same to the peer.
        let Some((_, tier, version, _)) = found
            .filter(|f| f.0 == peer_uid && f.1 == STATIC_TIER && f.3 == STATIC_RELEASE_PROVIDER)
        else {
            return g.refuse_release(peer_uid, digest, Refusal::Vault(VaultFault::NoSuchSecret));
        };
        #[cfg(test)]
        let defeat = g.cfg.defeat_release_policy;
        #[cfg(not(test))]
        let defeat = false;
        if !defeat {
            let Some(policy) = g.policy.as_ref() else {
                return g.refuse_release(peer_uid, digest, Refusal::NoPolicy);
            };
            let request = policy::Request {
                action: policy::Action::Release,
                uid: peer_uid,
                path: path.to_string(),
                tier,
                assurance: 0,
                // The copy has no local lifetime core can end. A rule bounding
                // the upstream lifetime denies, because a static secret has
                // none to state (ADR 0008).
                local_lifetime_secs: 1,
                upstream_lifetime_secs: None,
                scopes: Default::default(),
                destination: None,
                delivery_mode: DeliveryMode::SocketRelease,
            };
            if let Err(d) = policy.evaluate(&request) {
                return g.refuse_release(peer_uid, digest, Refusal::Policy(d));
            }
            #[cfg(test)]
            let defeat_explicit = g.cfg.defeat_release_explicit_mode;
            #[cfg(not(test))]
            let defeat_explicit = false;
            // ADR 0008 and ADR 0012 "Tier and exposure": a socket release puts
            // the plaintext in the peer, the Tier 0 weak path. Under `Team` the
            // opt-in is explicit: an `Allow` rule must name the mode itself.
            // No wildcard arm, so a new mode must state its rule here.
            let admitted = match policy.mode {
                Mode::Development => true,
                Mode::Team => defeat_explicit || names_socket_release(policy, &request),
            };
            if !admitted {
                return g.refuse_release(peer_uid, digest, Refusal::Policy(Denial::DeliveryMode));
            }
        }
        // The release record first. If it cannot be made durable, no value is
        // opened.
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            peer_uid,
            AuditAction::SecretRelease,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED_WEAK_PATH,
        )
        .with_detail(digest);
        g.commit(
            Event::SecretReleased {
                time: now,
                session_id: [0; 16],
                broker_uid: peer_uid,
                path: path.to_string(),
                version,
            },
            Some(meta),
        )?;
        let opened = {
            let seal = g.seal.as_ref().expect("checked");
            let v = g.vault.as_ref().expect("checked");
            let entry = v.latest_active(path).expect("found above");
            v.open_entry(seal, entry)
        };
        match opened {
            Ok(value) => Ok(ReleasedSecret {
                path: path.to_string(),
                version,
                value,
            }),
            Err(f) => Err(g.poison_vault(peer_uid, &f)),
        }
    }
}

#[cfg(test)]
#[path = "static_secret_tests.rs"]
mod tests;
