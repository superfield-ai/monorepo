//! A SCRAM-SHA-256 verifier of a Postgres broker's role password, released
//! to the peer that bootstraps the server (ADR 0013, "The server's own
//! bootstrap"; feature `melt-postgres-admin-password-via-ccsd`).
//!
//! Owner decisions, 6 November 2026: "passwords always come from credential
//! managers. ccsd is our inhouse one." and "ideally we always use brokers."
//! A Postgres server's own admin password is needed once, by `initdb`, to set
//! the admin role's password. Postgres stores a SCRAM-SHA-256 verifier
//! unchanged when it is given one in place of a password. So core computes a
//! verifier from the vault entry the role's broker reads and sends only that.
//! The plaintext never leaves core, and every later login as the role goes
//! through the role's broker. A child of [`crate::runtime`], so it shares the
//! runtime's single mutex, journal writer and vault.
//!
//! Rules, all fail closed, checked before any decryption:
//!
//! * The store is in its normal state and the vault is ready. No denial
//!   covers the peer's principal or the store.
//! * The entry exists, is held for a configured Postgres provider
//!   (`Config::pg_providers`), and its owner is the peer: the kernel UID of
//!   the connected socket, never a field of the request. A missing entry,
//!   another provider's entry and another owner's entry all answer
//!   `unknown secret`.
//! * Typed policy has an applicable `Allow` rule and no applicable `Deny`
//!   rule for action `Release`, the peer's UID, that exact path and the
//!   entry's tier, and the effective constraints name the `scram-verifier`
//!   delivery mode explicitly. An unbounded rule, a `socket-release` rule and
//!   an `environment` rule grant nothing here.
//! * The release is journaled and audited (`ScramVerifierRelease`, outcome
//!   `allowed`, and in `detail` the digest of the secret's name, never the
//!   password or the verifier) before the password is opened. If that record
//!   cannot be made durable, nothing is computed. A refusal is audited too.
//! * The verifier has a fresh 16-byte salt and 4,096 iterations, from the
//!   `postgres-protocol` codec the broker already uses ("Buy versus build",
//!   step 1). The opened password is zeroized as soon as the verifier exists.
//!   The codec's own SASLprep copy and salted password are not zeroized, as
//!   ADR 0013 step 4 states for the broker's exchange.
//!
//! What the verifier exposes: an attacker who holds it can mount an offline
//! guessing attack on the password, which a long random password
//! defeats, and can impersonate the server to a client of that role. It
//! cannot log in as the role. The outcome is therefore `allowed`, not
//! `allowed_weak_path`: no plaintext reached the peer.

use zeroize::Zeroizing;

use super::static_secret::secret_name_digest;
use super::*;
use crate::policy::{names_scram_verifier, DeliveryMode};

/// A verifier released to its peer. Not `Clone`, no `Debug` output of the
/// verifier, zeroized on drop.
pub struct ReleasedVerifier {
    pub path: String,
    /// The version of the password the verifier was computed from.
    pub version: u64,
    verifier: Zeroizing<String>,
}

impl ReleasedVerifier {
    /// `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`.
    pub fn expose(&self) -> &str {
        &self.verifier
    }
}

impl std::fmt::Debug for ReleasedVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleasedVerifier")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("verifier", &"<redacted>")
            .finish()
    }
}

impl Inner {
    /// Audits a refused verifier release with the name digest, then returns
    /// the refusal.
    fn refuse_verifier<T>(
        &mut self,
        uid: u32,
        digest: [u8; 32],
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::ScramVerifierRelease,
            [0; 16],
            epoch,
            refusal_code(&why),
        )
        .with_detail(digest);
        let t = (self.cfg.clock)().max(self.high_water);
        let _ = self.commit(Event::AuditOnly { time: t }, Some(meta));
        Err(why)
    }
}

impl Runtime {
    /// Releases a SCRAM-SHA-256 verifier of the active version of the
    /// Postgres broker entry `path` to `peer_uid`, the kernel UID of the
    /// connected socket peer. See the module documentation for every check.
    pub fn release_scram_verifier(
        &self,
        peer_uid: u32,
        path: &str,
    ) -> Result<ReleasedVerifier, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        g.vault_ready()?;
        let digest = secret_name_digest(path);
        let now = match g.now() {
            Ok(t) => t,
            Err(r) => return g.refuse_verifier(peer_uid, digest, r),
        };
        if g.is_denied(&Scope::Principal(peer_uid)) || g.is_denied(&Scope::Store) {
            return g.refuse_verifier(peer_uid, digest, Refusal::Denied);
        }
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .map(|e| (e.owner_uid, e.tier, e.version, e.provider.clone()));
        // Only a Postgres broker's role password has a verifier. A missing
        // entry, another kind and another owner's entry look the same.
        // A password whose only release is its Argon2id hash never has a
        // verifier, whatever the configuration names.
        let pg = |provider: &str| {
            provider != super::password_hash::PASSWORD_HASH_PROVIDER
                && g.cfg.pg_providers.contains(provider)
        };
        let Some((_, tier, version, _)) = found.filter(|f| f.0 == peer_uid && pg(&f.3)) else {
            return g.refuse_verifier(peer_uid, digest, Refusal::Vault(VaultFault::NoSuchSecret));
        };
        #[cfg(test)]
        let defeat = g.cfg.defeat_verifier_policy;
        #[cfg(not(test))]
        let defeat = false;
        if !defeat {
            let Some(policy) = g.policy.as_ref() else {
                return g.refuse_verifier(peer_uid, digest, Refusal::NoPolicy);
            };
            let request = policy::Request {
                action: policy::Action::Release,
                uid: peer_uid,
                path: path.to_string(),
                tier,
                assurance: 0,
                // The server keeps the verifier for as long as the role keeps
                // this password: core cannot end it. A rule bounding the
                // upstream lifetime denies, as for every static key.
                local_lifetime_secs: 1,
                upstream_lifetime_secs: None,
                scopes: Default::default(),
                destination: None,
                delivery_mode: DeliveryMode::ScramVerifier,
            };
            match policy.evaluate(&request) {
                Err(d) => return g.refuse_verifier(peer_uid, digest, Refusal::Policy(d)),
                // Explicit only: an unbounded rule does not grant a verifier.
                Ok(eff) if !names_scram_verifier(&eff) => {
                    return g.refuse_verifier(
                        peer_uid,
                        digest,
                        Refusal::Policy(Denial::DeliveryMode),
                    )
                }
                Ok(_) => {}
            }
        }
        // The release record first. If it cannot be made durable, the
        // password is not opened.
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            peer_uid,
            AuditAction::ScramVerifierRelease,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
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
            Ok(password) => {
                let verifier = Zeroizing::new(postgres_protocol::password::scram_sha_256(
                    password.as_slice(),
                ));
                drop(password);
                Ok(ReleasedVerifier {
                    path: path.to_string(),
                    version,
                    verifier,
                })
            }
            Err(f) => {
                if matches!(f, VaultFault::Tampered | VaultFault::Seal(_)) {
                    g.vault_poisoned = true;
                }
                Err(Refusal::Vault(f))
            }
        }
    }
}

#[cfg(test)]
#[path = "scram_verifier_tests.rs"]
mod tests;
