//! An Argon2id PHC string derived from a stored password, released to the
//! peer that stores it as its first administrator's credential (ADR 0012,
//! "The administrator's hash release"; feature
//! `melt-auth-admin-bootstrap-releases-only-a-hash`).
//!
//! ADR 0012 "Tier and exposure" gives a socket release of a static secret the
//! label of ADR 0008's Tier 0 weak path: the peer holds a copy of the
//! plaintext. An app's first administrator needs only what its password
//! store keeps, the Argon2id PHC string. So core derives that string from the
//! vault entry and sends only it, the same shape as the SCRAM verifier release
//! of ADR 0013 step 10. The plaintext never leaves core. A child of
//! [`crate::runtime`], so it shares the runtime's single mutex, journal writer
//! and vault.
//!
//! Rules, all fail closed, checked before any decryption:
//!
//! * The store is in its normal state and the vault is ready. No denial
//!   covers the peer's principal or the store.
//! * The entry exists, is held under the reserved provider identity
//!   [`PASSWORD_HASH_PROVIDER`], and its owner is the peer: the kernel UID of
//!   the connected socket, never a field of the request. A missing entry,
//!   another kind of entry and another owner's entry all answer
//!   `unknown secret`. An administrator imports the entry with `ccsd-ctl
//!   vault import --provider ccsd-password-hash`, or `ccsd-ctl secret sync`
//!   copies a Tier 1 one from another store (ADR 0041, amended 15 December
//!   2026). A synced entry is held after a restore of this store until one
//!   sync confirms it, and answers `unknown secret` meanwhile. No broker is ever served
//!   one, and the static and environment releases never serve one, so the
//!   hash is the only form in which such an entry leaves core.
//! * Typed policy has an applicable `Allow` rule and no applicable `Deny`
//!   rule for action `Release`, the peer's UID, that exact path and the
//!   entry's tier, and the effective constraints name the `argon2id-hash`
//!   delivery mode explicitly. An unbounded rule, a `socket-release` rule and
//!   an `environment` rule grant nothing here.
//! * The release is journaled and audited (`PasswordHashRelease`, outcome
//!   `allowed`, and in `detail` the digest of the secret's name, never the
//!   password or the hash) before the password is opened. If that record
//!   cannot be made durable, nothing is derived. A refusal is audited too.
//! * The hash is Argon2id version 19 at [`HASH_MEMORY_KIB`] KiB,
//!   [`HASH_PASSES`] passes and [`HASH_LANES`] lane, with a fresh random
//!   16-byte salt, from the bought `argon2` crate melt-auth already uses
//!   ("Buy versus build", step 1). The cost is melt-auth's default, above the
//!   OWASP floor melt-auth refuses to store below. The opened password is
//!   zeroized as soon as the hash exists. The work runs after the runtime's
//!   lock is released, so one release does not stall the other callers.
//!
//! What the hash exposes: an attacker who holds it can mount an offline
//! guessing attack on the password at Argon2id's cost per guess, which a long
//! random password defeats. It cannot sign in without a guess. The outcome is
//! therefore `allowed`, not `allowed_weak_path`: no plaintext reached the
//! peer, so this is not the weak path.

use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use zeroize::Zeroizing;

use super::static_secret::secret_name_digest;
use super::*;
use crate::policy::{names_argon2id_hash, DeliveryMode};

/// Reserved provider identity of a vault entry whose only release is its
/// Argon2id hash. Brokers, the static release and the environment release
/// never serve such an entry.
pub const PASSWORD_HASH_PROVIDER: &str = "ccsd-password-hash";

/// Argon2id memory cost of a released hash, in KiB: 64 MiB, melt-auth's
/// default (`KdfParams::DEFAULT`).
pub const HASH_MEMORY_KIB: u32 = 65_536;
/// Argon2id passes of a released hash.
pub const HASH_PASSES: u32 = 3;
/// Argon2id lanes of a released hash.
pub const HASH_LANES: u32 = 1;

/// A hash released to its peer. Not `Clone`, no `Debug` output of the hash,
/// zeroized on drop.
pub struct ReleasedHash {
    pub path: String,
    /// The version of the password the hash was derived from.
    pub version: u64,
    phc: Zeroizing<String>,
}

impl ReleasedHash {
    /// `$argon2id$v=19$m=<KiB>,t=<passes>,p=<lanes>$<salt>$<hash>`.
    pub fn expose(&self) -> &str {
        &self.phc
    }
}

impl std::fmt::Debug for ReleasedHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleasedHash")
            .field("path", &self.path)
            .field("version", &self.version)
            .field("phc", &"<redacted>")
            .finish()
    }
}

/// The Argon2id PHC string of `password` at the release cost, with a fresh
/// 16-byte salt. `Unavailable` when randomness or the hash fails.
fn derive(password: &[u8]) -> Result<Zeroizing<String>, Refusal> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| Refusal::Unavailable)?;
    let salt = SaltString::encode_b64(&salt).map_err(|_| Refusal::Unavailable)?;
    let params = Params::new(HASH_MEMORY_KIB, HASH_PASSES, HASH_LANES, None)
        .map_err(|_| Refusal::Unavailable)?;
    let phc = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password, &salt)
        .map_err(|_| Refusal::Unavailable)?;
    Ok(Zeroizing::new(phc.to_string()))
}

impl Inner {
    /// Audits a refused hash release with the name digest, then returns the
    /// refusal.
    fn refuse_hash<T>(&mut self, uid: u32, digest: [u8; 32], why: Refusal) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::PasswordHashRelease,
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
    /// Releases an Argon2id PHC string of the active version of the password
    /// entry `path` to `peer_uid`, the kernel UID of the connected socket
    /// peer. See the module documentation for every check.
    pub fn release_password_hash(
        &self,
        peer_uid: u32,
        path: &str,
    ) -> Result<ReleasedHash, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let digest = secret_name_digest(path);
        // No hash leaves the vault while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse_hash(peer_uid, digest, r);
        }
        g.vault_ready()?;
        let now = match g.now() {
            Ok(t) => t,
            Err(r) => return g.refuse_hash(peer_uid, digest, r),
        };
        if g.is_denied(&Scope::Principal(peer_uid)) || g.is_denied(&Scope::Store) {
            return g.refuse_hash(peer_uid, digest, Refusal::Denied);
        }
        let v = g.vault.as_ref().expect("checked");
        // After a restore a synced entry is held until one sync confirms it at
        // this incarnation, as for a static secret (ADR 0041), so a password
        // retired at its source after the backup has no hash here.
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
        // Only a password-hash entry has a released hash. A missing entry,
        // another kind and another owner's entry look the same.
        let Some((_, tier, version, _)) =
            found.filter(|f| f.0 == peer_uid && f.3 == PASSWORD_HASH_PROVIDER)
        else {
            return g.refuse_hash(peer_uid, digest, Refusal::Vault(VaultFault::NoSuchSecret));
        };
        #[cfg(test)]
        let defeat = g.cfg.defeat_hash_policy;
        #[cfg(not(test))]
        let defeat = false;
        if !defeat {
            let Some(policy) = g.policy.as_ref() else {
                return g.refuse_hash(peer_uid, digest, Refusal::NoPolicy);
            };
            let request = policy::Request {
                action: policy::Action::Release,
                uid: peer_uid,
                path: path.to_string(),
                tier,
                assurance: 0,
                // The app keeps the hash for as long as the subject keeps this
                // password: core cannot end it. A rule bounding the upstream
                // lifetime denies, as for every static key.
                local_lifetime_secs: 1,
                upstream_lifetime_secs: None,
                scopes: Default::default(),
                destination: None,
                delivery_mode: DeliveryMode::Argon2idHash,
            };
            match policy.evaluate(&request) {
                Err(d) => return g.refuse_hash(peer_uid, digest, Refusal::Policy(d)),
                // Explicit only: an unbounded rule does not grant a hash.
                Ok(eff) if !names_argon2id_hash(&eff) => {
                    return g.refuse_hash(peer_uid, digest, Refusal::Policy(Denial::DeliveryMode))
                }
                Ok(_) => {}
            }
        }
        // The release record first. If it cannot be made durable, the
        // password is not opened.
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            peer_uid,
            AuditAction::PasswordHashRelease,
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
        let password = match opened {
            Ok(password) => password,
            Err(f) => {
                return Err(g.poison_vault(peer_uid, &f));
            }
        };
        // The memory-hard work runs without the runtime's lock.
        drop(g);
        let phc = derive(password.as_slice());
        drop(password);
        Ok(ReleasedHash {
            path: path.to_string(),
            version,
            phc: phc?,
        })
    }
}

#[cfg(test)]
#[path = "password_hash_tests.rs"]
mod tests;
