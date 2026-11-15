//! A static secret set as an environment variable in the authorized
//! workload's container at activation: the lower-security opt-in.
//!
//! Owner decisions, 6 November 2026, in the owner's words: "passwords always
//! come from credential managers. ccsd is our inhouse one." and "ideally we
//! always use brokers. CCSD users have the option of having an environment
//! variable be set up in the container, but that is a lower security option."
//! A broker is the default. This module is the opt-in only. Canon: runtime
//! chapter 7 (`docs/technical/runtime-architecture/07-credentials-ccsd.md`,
//! the `ccsd-env` row and "Environment delivery, the lower-security opt-in")
//! and ADR 0012 ("Environment delivery").
//!
//! A child of [`crate::runtime`], so it shares the runtime's single mutex,
//! journal writer and vault. Rules, all fail closed:
//!
//! * The release is tied to one bound session: the session the lifecycle
//!   watcher bound to the exact prepared incarnation (chapter 7 step 5). An
//!   unbound, expired, denied or stale-epoch session releases nothing. So the
//!   value can only be handed to the activation of that one incarnation, and
//!   fastenv puts it only into that incarnation's barrier release.
//! * The entry must be a static secret (ADR 0012) owned by the session's
//!   principal, at Tier 0.
//! * Typed policy must allow action `Release` for that UID, that exact path and
//!   Tier 0 with the `Environment` delivery mode, and the effective constraints
//!   must name `Environment` explicitly. A rule that leaves the delivery modes
//!   unbounded does not opt in, and a `socket-release` rule does not either.
//! * Development only (ADR 0008: "Production policy may not select a
//!   guard-side delivery (`fd`, `memfd`, environment) for a `static` secret").
//!   The applied policy's mode must be `Development`. Any other mode, `Team`
//!   today and every production profile after it, is refused
//!   [`Refusal::DevelopmentOnly`] by name, before the value is opened.
//! * The release is journaled and audited (`SecretRelease`, outcome
//!   `allowed_weak_path`, the session id, and in `detail` the digest of the
//!   secret's name) before the value is opened. A refusal is audited with the
//!   same digest. The value is never in a record.
//! * Core never writes the value to a file, the environment or a log line.
//!   [`EnvEntry`] has no `Debug` output of the value and zeroizes on drop.
//!
//! The exposure is stated in [`ENV_EXPOSURE`], which the caller records with
//! the run, as file mode records its own.

use zeroize::Zeroizing;

use super::static_secret::{secret_name_digest, STATIC_RELEASE_PROVIDER};
use super::*;
use crate::audit::OUTCOME_ALLOWED_WEAK_PATH;
use crate::binding::ActivationReceipt;
use crate::policy::{names_environment, DeliveryMode, Mode};

/// The only tier an environment release serves, as for a socket release.
const STATIC_TIER: u8 = 0;

/// Longest environment variable name accepted.
const MAX_ENV_NAME: usize = 128;

/// The exposure record of the environment delivery mode. Lower security than
/// a broker and than a socket release: the value sits in the process
/// environment for the life of the process.
pub const ENV_EXPOSURE: &str = "ccsd-env: lower security, opted in per policy rule. \
The plaintext is in the workload's process environment from activation to exit. \
The workload, every child that inherits its environment, and any process that can read \
its /proc environ or inspect its container can copy it. A copy cannot be recalled by \
denial, session expiry or unmounting. Rotation (ADR 0007) is the only remedy.";

/// Whether `name` may carry a released secret: `[A-Z_][A-Z0-9_]*`, at most
/// 128 bytes, and not one the loader or the launcher owns (`LD_*`, `PATH`,
/// `HOME`), so a secret can never redirect what the workload executes.
pub fn valid_env_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_ENV_NAME
        && !b[0].is_ascii_digit()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && !name.starts_with("LD_")
        && name != "PATH"
        && name != "HOME"
}

/// One secret released for one environment variable. Not `Clone`, no `Debug`
/// output of the value, zeroized on drop.
pub struct EnvEntry {
    /// The variable's name in the workload.
    pub name: String,
    /// The secret's path in the vault.
    pub path: String,
    pub version: u64,
    value: Zeroizing<Vec<u8>>,
}

impl EnvEntry {
    /// An entry another release of this runtime made, such as a SCRAM
    /// verifier ([`Runtime::release_scram_verifier_env`]).
    pub(super) fn new(name: &str, path: &str, version: u64, value: Zeroizing<Vec<u8>>) -> Self {
        Self {
            name: name.to_string(),
            path: path.to_string(),
            version,
            value,
        }
    }

    pub fn expose(&self) -> &[u8] {
        &self.value
    }
}

impl std::fmt::Debug for EnvEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvEntry")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("version", &self.version)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// What CCSD hands the runtime with an activation receipt: the variables to
/// set at the barrier release of exactly one incarnation, bound by its id and
/// activation nonce. The runtime refuses it for any other incarnation.
#[derive(Debug)]
pub struct EnvRelease {
    pub session_id: [u8; 16],
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub entries: Vec<EnvEntry>,
}

impl EnvRelease {
    /// The type 71 `ActivationReceiptEnv` message for `receipt`: the receipt,
    /// this release's incarnation and nonce, and each variable. The values
    /// are copied into [`ccsd_protocol::SecretBytes`], which never debug-print
    /// and are zeroed on drop.
    pub fn to_wire(&self, receipt: &ActivationReceipt) -> ccsd_protocol::ActivationReceiptEnv {
        ccsd_protocol::ActivationReceiptEnv {
            receipt: receipt.to_wire(),
            incarnation_id: self.incarnation_id,
            nonce: self.nonce,
            entries: self
                .entries
                .iter()
                .map(|e| ccsd_protocol::EnvVar {
                    name: e.name.clone(),
                    value: ccsd_protocol::SecretBytes::new(e.expose().to_vec()),
                })
                .collect(),
        }
    }

    /// The `ccsd-protocol` frame payload of [`Self::to_wire`]: the bytes
    /// fastenv's `present_receipt` frame takes, hex encoded. The caller must
    /// zero the returned buffer after use.
    pub fn frame_payload(
        &self,
        receipt: &ActivationReceipt,
        request_id: [u8; 16],
    ) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(
            ccsd_protocol::Frame {
                request_id,
                message: ccsd_protocol::Message::ActivationReceiptEnv(self.to_wire(receipt)),
            }
            .encode_payload(),
        )
    }
}

impl Inner {
    /// Audits a refused environment release with the session and the name
    /// digest, then returns the refusal.
    fn refuse_env<T>(
        &mut self,
        uid: u32,
        session_id: [u8; 16],
        digest: [u8; 32],
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::SecretRelease,
            session_id,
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
    /// Releases the active version of the static secret `path`, to be set as
    /// the environment variable `env_name` at the activation of the
    /// incarnation that session `session_id` of `uid` is bound to.
    ///
    /// Checked before any decryption: the store is normal and the vault ready;
    /// the session is `uid`'s, bound, live, undenied and at the current policy
    /// epoch; the name is a valid variable name; the entry is a static secret
    /// owned by `uid` at Tier 0; typed policy allows action `Release` for
    /// `uid`, the exact path and Tier 0 with the `Environment` delivery mode,
    /// and the effective constraints name `Environment`. The release is
    /// journaled and audited before the value is opened.
    pub fn release_static_secret_env(
        &self,
        uid: u32,
        session_id: [u8; 16],
        env_name: &str,
        path: &str,
    ) -> Result<EnvEntry, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let digest = secret_name_digest(path);
        // No secret leaves the vault while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse_env(uid, session_id, digest, r);
        }
        g.vault_ready()?;
        let now = g.check_session(uid, &session_id, AuditAction::SecretRelease)?;
        if g.sessions[&session_id].status != Status::Bound {
            // Only a session bound to the prepared incarnation names a workload.
            return g.refuse_env(uid, session_id, digest, Refusal::Replay);
        }
        if !valid_env_name(env_name) {
            return g.refuse_env(uid, session_id, digest, Refusal::Vault(VaultFault::BadName));
        }
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .map(|e| (e.owner_uid, e.tier, e.version, e.provider.clone()));
        // A missing secret, a broker's root and another owner's secret look
        // the same.
        let Some((_, tier, version, _)) =
            found.filter(|f| f.0 == uid && f.1 == STATIC_TIER && f.3 == STATIC_RELEASE_PROVIDER)
        else {
            return g.refuse_env(
                uid,
                session_id,
                digest,
                Refusal::Vault(VaultFault::NoSuchSecret),
            );
        };
        #[cfg(test)]
        let defeat = g.cfg.defeat_env_policy;
        #[cfg(not(test))]
        let defeat = false;
        if !defeat {
            let Some(policy) = g.policy.as_ref() else {
                return g.refuse_env(uid, session_id, digest, Refusal::NoPolicy);
            };
            let request = policy::Request {
                action: policy::Action::Release,
                uid,
                path: path.to_string(),
                tier,
                assurance: 0,
                // As for a socket release: the copy has no lifetime core can
                // end, and a rule bounding the upstream lifetime denies.
                local_lifetime_secs: 1,
                upstream_lifetime_secs: None,
                scopes: Default::default(),
                destination: None,
                delivery_mode: DeliveryMode::Environment,
            };
            // ADR 0008: the environment is a development-only weak path.
            if policy.mode != Mode::Development {
                return g.refuse_env(uid, session_id, digest, Refusal::DevelopmentOnly);
            }
            match policy.evaluate(&request) {
                Err(d) => return g.refuse_env(uid, session_id, digest, Refusal::Policy(d)),
                // The opt-in is explicit: an unbounded rule does not grant it.
                Ok(eff) if !names_environment(&eff) => {
                    return g.refuse_env(
                        uid,
                        session_id,
                        digest,
                        Refusal::Policy(Denial::DeliveryMode),
                    )
                }
                Ok(_) => {}
            }
        }
        // The release record first. If it cannot be made durable, no value is
        // opened.
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::SecretRelease,
            session_id,
            epoch,
            OUTCOME_ALLOWED_WEAK_PATH,
        )
        .with_detail(digest);
        g.commit(
            Event::SecretReleased {
                time: now,
                session_id,
                broker_uid: uid,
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
            // An environment value cannot hold a NUL byte. It is dropped
            // (zeroized), never truncated.
            Ok(value) if value.contains(&0) => Err(Refusal::Vault(VaultFault::BadName)),
            Ok(value) => Ok(EnvEntry {
                name: env_name.to_string(),
                path: path.to_string(),
                version,
                value,
            }),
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
#[path = "env_release_tests.rs"]
mod tests;
