//! A client for the CCSD `ccsd` daemon: key create, inspect, and sign over its local socket, and the
//! administrator's vault calls `melt init-host` stores database role passwords with (`VaultInit`,
//! `VaultImport` for the Postgres broker, `SecretStore` for the lower-security environment opt-in), the import of a
//! path's first version only (`VaultImportNew`, wire type 70), which `melt init-host` records epochs with and asks
//! whether a path is held with, and the
//! SCRAM verifier release that bootstraps a Postgres server without its admin password (`ScramVerifierRelease`),
//! and the static secret release (`SecretRelease`, ccsd's Tier 0 weak path), and the
//! Argon2id hash release (`PasswordHashRelease`) that hands melt-auth its first administrator's credential without the
//! password,
//! and the session prepare and watcher bind with environment (`SessionPrepare`, `WatcherSessionBindEnv`) that
//! `melt deploy` sends between a fastenv prepare and activate for the lower-security environment opt-in,
//! and the watcher bind with a SCRAM verifier (`WatcherSessionBindScramVerifier`, wire type 75) that sets a Postgres
//! admin role's verifier in a prepared job's environment at activation without the verifier reaching this process.
//! It also signs a Melt release manifest with a durable code-signing key that never leaves CCSD
//! (`SigningKeyPublic`, wire type 216, and `KeySignTyped` format 2, ccsd ADR 0040), and
//! [`verify_release_manifest`] checks such a signature.
//!
//! Melt links `ccsd-protocol` for the wire format. That crate owns the framing, the message types, the
//! error codes, and the deterministic CBOR codec. This module owns only the connection: the timeouts,
//! the request IDs, and the rule that a refusal closes the client. The link follows step 7 of "Buy versus
//! build" in `docs/engineering-strategy.md`: two Superfield products need the protocol, so it is a
//! Superfield library. `scripts/product-deps.toml` allows the link. The `golden_*` tests pin the bytes
//! this client sends, so a drift in `ccsd-protocol` fails here.
//!
//! Keys are ECDSA P-256. A key belongs to the UID of the process that created it. Only that UID may
//! inspect or sign with it. The daemon decides the UID from the kernel, not from anything sent. A
//! signature covers [`SIGN_DOMAIN`] followed by the message, so a verifier must prepend the same prefix.
//! The daemon closes the connection after any refusal, so this client does too.

use ccsd_protocol::{read_frame, write_frame, Frame, Message, ReadError, RequestId};
use melt_web_bundle::{signed_bytes, FORMAT_MELT_RELEASE_MANIFEST};
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub use ccsd_protocol::{
    KeyId, KEY_ID_LEN, PUBLIC_KEY_LEN, SIGNATURE_LEN, SIGN_DOMAIN, TYPED_SIGN_DOMAIN, VERSION,
};

/// What a refused `SessionRenew` means (ccsd ADR 0035, item 11). Every loop that renews a session reads the refusal
/// code through it.
pub use ccsd_protocol::renewal::{judge as judge_renewal, RenewRefusal};

/// Why the daemon refused a request. It is CCSD's own error code. A code outside CCSD's registry fails
/// to decode, so it arrives as [`CcsdError::Protocol`].
pub use ccsd_protocol::ErrorCode as Refusal;

/// Longest message the daemon will sign, and the longest `Ping` body. It is CCSD's string limit.
pub const MAX_MESSAGE_LEN: usize = ccsd_protocol::MAX_STRING_LEN;

#[derive(Debug)]
pub enum CcsdError {
    /// The socket failed, or the connection was already closed by an earlier refusal.
    Io(io::Error),
    /// The daemon refused the request and closed the connection.
    Refused(Refusal),
    /// The reply did not match the protocol.
    Protocol(String),
    /// The message is longer than the daemon will accept.
    MessageTooLong,
    /// The daemon's runtime refused a control request (`RuntimeRefused`). The reason is CCSD's own text, which
    /// never holds a secret value.
    RuntimeRefused { code: u16, reason: String },
}

impl fmt::Display for CcsdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CcsdError::Io(e) => write!(f, "ccsd socket: {e}"),
            CcsdError::Refused(r) => write!(f, "ccsd refused: {r:?}"),
            CcsdError::Protocol(what) => write!(f, "ccsd protocol: {what}"),
            CcsdError::MessageTooLong => write!(f, "message longer than {MAX_MESSAGE_LEN} bytes"),
            CcsdError::RuntimeRefused { code, reason } => {
                write!(f, "ccsd refused (code {code}): {reason}")
            }
        }
    }
}

impl std::error::Error for CcsdError {}

impl From<io::Error> for CcsdError {
    fn from(e: io::Error) -> Self {
        CcsdError::Io(e)
    }
}

fn protocol(what: &str) -> CcsdError {
    CcsdError::Protocol(what.to_string())
}

/// A key the daemon holds. The private half never leaves the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    pub key_id: KeyId,
    pub public_key: [u8; PUBLIC_KEY_LEN],
}

/// The prepared fastenv incarnation a session is for, as fastenv's `attest` read reports it, and the secret
/// path and tier the session's `Authorize` names. Every field is an intent: CCSD's watcher reads the prepared
/// record from fastenv itself and refuses a bind that does not match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRequest {
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
    pub path: String,
    pub tier: u8,
    pub local_lifetime_secs: u64,
    /// The `HOST:PORT` the session names as the one it is for, which CCSD checks against the `destinations` of every
    /// rule that matches. CCSD compares the text exactly. `None` names none, and a matching rule that lists
    /// destinations then refuses the session (`MissingValue`).
    pub destination: Option<String>,
}

/// One connection to `ccsd`.
pub struct CcsdClient {
    stream: Option<UnixStream>,
}

impl CcsdClient {
    /// Connect to the daemon's socket. The connect, and every read and write, gives up after `timeout`.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<CcsdClient, CcsdError> {
        let stream = connect_within(socket, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(CcsdClient {
            stream: Some(stream),
        })
    }

    /// Wait until the daemon has made a reply readable, without guessing how long scheduling takes.
    pub fn wait_readable(&self, timeout: Duration) -> Result<bool, CcsdError> {
        let stream = self.stream.as_ref().ok_or_else(|| {
            CcsdError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed",
            ))
        })?;
        let mut poll = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
        let result = unsafe { libc::poll(&mut poll, 1, millis) };
        if result < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(result > 0 && (poll.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0)
    }

    /// Round-trip `data` to check the daemon is alive and accepts this process.
    pub fn ping(&mut self, data: &[u8]) -> Result<(), CcsdError> {
        if data.len() > MAX_MESSAGE_LEN {
            return Err(CcsdError::MessageTooLong);
        }
        match self.call(Message::Ping(data.to_vec()))? {
            Message::Pong(echo) if echo == data => Ok(()),
            _ => Err(protocol("Ping did not get its Pong")),
        }
    }

    /// Create a key owned by this process's UID.
    pub fn create_key(&mut self) -> Result<KeyInfo, CcsdError> {
        let reply = self.call(Message::KeyCreate)?;
        key_info(reply)
    }

    /// Describe a key this process's UID owns.
    pub fn inspect_key(&mut self, key_id: &KeyId) -> Result<KeyInfo, CcsdError> {
        let reply = self.call(Message::KeyInspect(*key_id))?;
        key_info(reply)
    }

    /// Sign [`SIGN_DOMAIN`] followed by `message` with a key this process's UID owns.
    pub fn sign(
        &mut self,
        key_id: &KeyId,
        message: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], CcsdError> {
        if message.len() > MAX_MESSAGE_LEN {
            return Err(CcsdError::MessageTooLong);
        }
        let request = Message::KeySign {
            key_id: *key_id,
            message: message.to_vec(),
        };
        match self.call(request)? {
            Message::Signature(sig) => Ok(sig),
            _ => Err(protocol("KeySign did not get a Signature")),
        }
    }

    /// The ID and public key of the durable code-signing key `name` (wire type 216, ccsd ADR 0040). CCSD answers
    /// the key's owner UID and its administrators, and refuses anyone else as `Unauthorized`.
    pub fn signing_key_public(&mut self, name: &str) -> Result<KeyInfo, CcsdError> {
        let reply = self.call(Message::SigningKeyPublic {
            name: name.to_string(),
        })?;
        key_info(reply)
    }

    /// Sign the release manifest `manifest`, release `version`, with the code-signing key `key_id` that this
    /// process's UID owns (`KeySignTyped` format 2, ccsd ADR 0040). `manifest` is the exact bytes of the bundle's
    /// `manifest.json`, and the approved digest is its SHA-256. CCSD signs [`TYPED_SIGN_DOMAIN`], the byte 2 and
    /// the manifest, under its typed policy, and never signs a version equal to or below one the key has signed. A
    /// refusal is `RuntimeRefused` with CCSD's code. Check the answer with [`verify_release_manifest`].
    pub fn sign_release_manifest(
        &mut self,
        key_id: &KeyId,
        version: u64,
        manifest: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], CcsdError> {
        if manifest.len() > MAX_MESSAGE_LEN {
            return Err(CcsdError::MessageTooLong);
        }
        match self.call(Message::KeySignTyped {
            key_id: *key_id,
            format: FORMAT_MELT_RELEASE_MANIFEST,
            nonce: version,
            approved_digest: Sha256::digest(manifest).into(),
            payload: manifest.to_vec(),
        })? {
            Message::Signature(sig) => Ok(sig),
            _ => Err(protocol("KeySignTyped did not get a Signature")),
        }
    }

    /// Create the vault. Administrators only. A vault that exists already is refused by CCSD; that refusal is
    /// `RuntimeRefused` whose reason names it, and [`CcsdError::is_vault_exists`] reads it.
    pub fn vault_init(&mut self) -> Result<(), CcsdError> {
        match self.call(Message::VaultInit)? {
            Message::ControlOk => Ok(()),
            _ => Err(protocol("VaultInit did not get ControlOk")),
        }
    }

    /// Import `material` as a new version of `path`, held for `owner_uid`, at `tier`, for the broker of
    /// `provider` (ccsd ADR 0008 and 0013). Administrators only. Returns the version.
    pub fn vault_import(
        &mut self,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        material: &[u8],
    ) -> Result<u64, CcsdError> {
        let reply = self.call(Message::VaultImport {
            owner_uid,
            path: path.to_string(),
            tier,
            provider: provider.to_string(),
            material: material.to_vec(),
        })?;
        version(reply, "VaultImport")
    }

    /// As [`CcsdClient::vault_import`], for the first version of `path` only (wire type 70). A path
    /// that holds an active version is refused, with nothing changed, and [`CcsdError::is_already_imported`] reads that
    /// refusal. CCSD makes the check and the commit under one lock, so of two callers one creates the path.
    /// Administrators only. Returns the version.
    pub fn vault_import_new(
        &mut self,
        owner_uid: u32,
        path: &str,
        tier: u8,
        provider: &str,
        material: &[u8],
    ) -> Result<u64, CcsdError> {
        let reply = self.call(import_new(owner_uid, path, tier, provider, material))?;
        version(reply, "VaultImportNew")
    }

    /// Whether `path` holds an active vault entry, of any owner and kind. It changes nothing. It sends `VaultImportNew`
    /// with no material, which CCSD refuses either way: `Vault(AlreadyImported)` when the path holds an active version,
    /// and otherwise `Vault(TooLarge)`, because CCSD stores no empty value. Any other answer is an error, so a caller
    /// never takes a refusal it does not know for an absent path. A path whose every version was retired holds no
    /// active entry. Administrators only. A refusal closes the client.
    pub fn vault_holds(&mut self, path: &str) -> Result<bool, CcsdError> {
        // No entry is made, so the owner, tier and provider name nothing. CCSD only requires a tier it serves.
        match self.vault_import_new(0, path, 1, "melt-probe", &[]) {
            Err(e) if e.is_already_imported() => Ok(true),
            Err(CcsdError::RuntimeRefused { reason, .. }) if reason == "Vault(TooLarge)" => {
                Ok(false)
            }
            Err(e) => Err(e),
            Ok(_) => Err(protocol("CCSD stored a version with no material")),
        }
    }

    /// Store `secret` as a static secret CCSD releases only to `owner_uid` (ccsd ADR 0012), the store the
    /// lower-security environment opt-in reads. Administrators only. Returns the version.
    pub fn secret_store(
        &mut self,
        owner_uid: u32,
        path: &str,
        secret: &[u8],
    ) -> Result<u64, CcsdError> {
        let reply = self.call(Message::SecretStore {
            owner_uid,
            path: path.to_string(),
            secret: ccsd_protocol::SecretBytes::new(secret.to_vec()),
        })?;
        version(reply, "SecretStore")
    }

    /// Ask for the active version of the static secret `path` (wire type 59, ccsd ADR 0012, socket release). CCSD
    /// decides from this process's kernel UID and its policy: the peer must own the entry, and an `Allow` rule must
    /// select action `Release`, this UID, the path and Tier 0 with the `socket-release` delivery mode. Returns the
    /// secret and its version. The secret is zeroized on drop and never appears in an error. A Development policy also
    /// admits a rule with unbounded delivery modes. A Team policy releases only when an `Allow` rule itself names
    /// `socket-release`, and otherwise CCSD refuses `unauthorized peer: policy DeliveryMode` (ccsd ADR 0012 "Tier and
    /// exposure"). Under both it is the Tier 0 weak path of ccsd ADR 0008: this process holds the plaintext. melt-auth
    /// does not use it: its first administrator takes [`CcsdClient::password_hash_release`].
    pub fn secret_release(
        &mut self,
        path: &str,
    ) -> Result<(zeroize::Zeroizing<Vec<u8>>, u64), CcsdError> {
        match self.call(Message::SecretRelease {
            path: path.to_string(),
        })? {
            Message::SecretReleased {
                path: got,
                version,
                secret,
            } if got == path => Ok((zeroize::Zeroizing::new(secret.expose().to_vec()), version)),
            _ => Err(protocol("SecretRelease did not get its SecretReleased")),
        }
    }

    /// Ask for a SCRAM-SHA-256 verifier of the Postgres broker entry `path` (wire type 68, ccsd ADR 0013, "The
    /// server's own bootstrap"). CCSD decides from this process's kernel UID and its policy, and sends only the
    /// verifier, `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`, never the password. Returns the
    /// verifier and the version of the password it was computed from. The verifier is zeroized on drop.
    pub fn scram_verifier_release(
        &mut self,
        path: &str,
    ) -> Result<(zeroize::Zeroizing<String>, u64), CcsdError> {
        match self.call(Message::ScramVerifierRelease {
            path: path.to_string(),
        })? {
            Message::ScramVerifierReleased {
                path: got,
                version,
                verifier,
            } if got == path => {
                let text = std::str::from_utf8(verifier.expose())
                    .ok()
                    .filter(|v| v.starts_with("SCRAM-SHA-256$"))
                    .ok_or_else(|| protocol("the verifier is not a SCRAM-SHA-256 verifier"))?;
                Ok((zeroize::Zeroizing::new(text.to_string()), version))
            }
            _ => Err(protocol(
                "ScramVerifierRelease did not get its ScramVerifierReleased",
            )),
        }
    }

    /// Ask for an Argon2id PHC string derived from the password entry `path` (wire type 73, ccsd ADR 0012, "The
    /// administrator's hash release"). CCSD decides from this process's kernel UID and its policy, and sends only the
    /// hash, `$argon2id$v=19$m=..,t=..,p=..$<salt>$<hash>`, never the password. Returns the PHC string and the version
    /// of the password it was derived from. The string is zeroized on drop and never appears in an error. melt-auth
    /// stores its first administrator this way (`melt_auth::password::Passwords::bootstrap_admin`).
    pub fn password_hash_release(
        &mut self,
        path: &str,
    ) -> Result<(zeroize::Zeroizing<String>, u64), CcsdError> {
        match self.call(Message::PasswordHashRelease {
            path: path.to_string(),
        })? {
            Message::PasswordHashReleased {
                path: got,
                version,
                phc,
            } if got == path => {
                let text = std::str::from_utf8(phc.expose())
                    .ok()
                    .filter(|v| v.starts_with("$argon2id$"))
                    .ok_or_else(|| protocol("the hash is not an Argon2id PHC string"))?;
                Ok((zeroize::Zeroizing::new(text.to_string()), version))
            }
            _ => Err(protocol(
                "PasswordHashRelease did not get its PasswordHashReleased",
            )),
        }
    }

    /// Prepare an inactive session for one prepared fastenv incarnation (wire type 39, runtime chapter 7 step
    /// 2). CCSD takes this process's kernel UID as the principal and checks `Authorize` on `path` at `tier` under
    /// its policy. The session stays inactive until a watcher bind ties it to that incarnation. Returns its id.
    pub fn session_prepare(&mut self, s: &SessionRequest) -> Result<[u8; 16], CcsdError> {
        match self.call(Message::SessionPrepare {
            service_id: s.service_id,
            incarnation_id: s.incarnation_id,
            nonce: s.nonce,
            digest: s.digest,
            job_deadline: None,
            path: s.path.clone(),
            tier: s.tier,
            assurance: 0,
            local_lifetime_secs: s.local_lifetime_secs,
            upstream_lifetime_secs: None,
            scopes: Vec::new(),
            destination: s.destination.clone(),
            // The daemon maps every value but `file` to `ccsd-proxy`: the session is the activation binding.
            delivery_mode: 2,
        })? {
            Message::SessionPrepared { session_id } => Ok(session_id),
            _ => Err(protocol("SessionPrepare did not get its SessionPrepared")),
        }
    }

    /// Prepare and bind a broker session for the workload UID `owner_uid` as an administrator (wire type 65, what
    /// `ccsd-ctl session bind` sends). CCSD refuses a caller that is not an `--admin` UID, and checks `Authorize` on
    /// `path` for `owner_uid` under its policy. Returns the session id. `melt deploy` starts a rotation-mode broker
    /// with it (feature `melt-deploy-starts-pg-broker-in-rotation-mode`).
    #[allow(clippy::too_many_arguments)]
    pub fn operator_session_bind(
        &mut self,
        owner_uid: u32,
        service_id: [u8; 16],
        incarnation_id: [u8; 16],
        digest: [u8; 32],
        path: &str,
        tier: u8,
        local_lifetime_secs: u64,
        scopes: &[String],
        destination: &str,
    ) -> Result<[u8; 16], CcsdError> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| CcsdError::Io(io::Error::other("no randomness for a nonce")))?;
        match self.call(Message::OperatorSessionBind {
            owner_uid,
            service_id,
            incarnation_id,
            nonce,
            digest,
            path: path.to_string(),
            tier,
            local_lifetime_secs,
            scopes: scopes.to_vec(),
            destination: destination.to_string(),
        })? {
            Message::SessionPrepared { session_id } => Ok(session_id),
            _ => Err(protocol("OperatorSessionBind did not get SessionPrepared")),
        }
    }

    /// Renew a session this UID owns (wire type 44). `incarnation_id`, `service_id` and `digest` are the ones the
    /// session was bound with, and `observed_at` is the caller's clock in Unix seconds. CCSD refuses a renewal that
    /// comes less than 20 seconds after the last one (refusal 8, or 9 when the window would not grow), and refuses a
    /// session it does not know, such as one an unclean restart closed (refusal 12). [`judge_renewal`] says what each
    /// refusal means. Returns the new expiry. `melt deploy`'s broker supervisor sends it (feature
    /// `melt-deploy-pg-broker-session-renewal`).
    pub fn session_renew(
        &mut self,
        session: [u8; 16],
        incarnation_id: [u8; 16],
        service_id: [u8; 16],
        digest: [u8; 32],
        observed_at: u64,
    ) -> Result<u64, CcsdError> {
        match self.call(Message::SessionRenew {
            session_id: session,
            incarnation_id,
            service_id,
            digest,
            observed_at,
        })? {
            Message::SessionRenewed { expires_at, .. } => Ok(expires_at),
            _ => Err(protocol("SessionRenew did not get SessionRenewed")),
        }
    }

    /// Renew a session whose principal is another UID, as an administrator (wire type 222, ccsd ADR 0035, item 14).
    /// CCSD refuses a caller that is not an `--admin` UID, and checks the session as `owner_uid`'s: the binding, the
    /// observation and the window are the owner's own renewal's. The other arguments are as for
    /// [`Self::session_renew`]. Returns the new expiry. `melt deploy`'s broker supervisor sends it when a
    /// declaration's `owner_uid` is not the deploying UID (feature
    /// `melt-separate-accounts-for-ccsd-brokers-and-workloads`).
    pub fn operator_session_renew(
        &mut self,
        owner_uid: u32,
        session: [u8; 16],
        incarnation_id: [u8; 16],
        service_id: [u8; 16],
        digest: [u8; 32],
        observed_at: u64,
    ) -> Result<u64, CcsdError> {
        match self.call(Message::OperatorSessionRenew {
            owner_uid,
            session_id: session,
            incarnation_id,
            service_id,
            digest,
            observed_at,
        })? {
            Message::SessionRenewed { expires_at, .. } => Ok(expires_at),
            _ => Err(protocol("OperatorSessionRenew did not get SessionRenewed")),
        }
    }

    /// Bind `session` to the prepared incarnation through CCSD's enrolled lifecycle watcher and set each
    /// `(variable, static secret path)` in that incarnation's environment at its activation (wire type 72, the
    /// lower-security opt-in of ccsd ADR 0012). CCSD presents the receipt and the variables to fastenv itself and
    /// answers `ControlOk`: no value ever comes back to this client. A refusal is CCSD's `RuntimeRefused`, whose
    /// reason names the fault, such as `DevelopmentOnly` when the applied policy is not a Development profile.
    pub fn watcher_session_bind_env(
        &mut self,
        session: [u8; 16],
        s: &SessionRequest,
        env: &[(String, String)],
    ) -> Result<(), CcsdError> {
        match self.call(Message::WatcherSessionBindEnv {
            session_id: session,
            domain: s.domain.clone(),
            deployment: s.deployment.clone(),
            service_id: s.service_id,
            generation: s.generation,
            incarnation_id: s.incarnation_id,
            digest: s.digest,
            nonce: s.nonce,
            env: env
                .iter()
                .map(|(name, path)| ccsd_protocol::EnvBinding {
                    name: name.clone(),
                    path: path.clone(),
                })
                .collect(),
        })? {
            Message::ControlOk => Ok(()),
            _ => Err(protocol("WatcherSessionBindEnv did not get ControlOk")),
        }
    }

    /// Bind `session` to the prepared incarnation through CCSD's enrolled lifecycle watcher and set `variable` in
    /// that incarnation's environment at its activation to a SCRAM-SHA-256 verifier of the Postgres provider's vault
    /// entry `path` (wire type 75, ccsd ADR 0013 step 10). CCSD presents the receipt and the verifier to fastenv
    /// itself and answers `ControlOk`: the verifier never comes back to this client, so it is in no spec, file or
    /// record here. A refusal is CCSD's `RuntimeRefused`, whose reason names the fault, such as a policy without a
    /// `Release` rule naming the `scram-verifier` delivery mode. The session must have been prepared for `path` at
    /// its tier ([`CcsdClient::session_prepare`]).
    pub fn watcher_session_bind_scram_verifier(
        &mut self,
        session: [u8; 16],
        s: &SessionRequest,
        variable: &str,
        path: &str,
    ) -> Result<(), CcsdError> {
        match self.call(bind_scram_verifier(session, s, variable, path))? {
            Message::ControlOk => Ok(()),
            _ => Err(protocol(
                "WatcherSessionBindScramVerifier did not get ControlOk",
            )),
        }
    }

    fn call(&mut self, message: Message) -> Result<Message, CcsdError> {
        let result = self.exchange(message);
        if result.is_err() {
            // A refusal or a broken reply leaves the stream unusable. Either the daemon has closed it, or
            // we no longer know where the next frame starts.
            self.stream = None;
        }
        result
    }

    fn exchange(&mut self, message: Message) -> Result<Message, CcsdError> {
        let stream = self.stream.as_mut().ok_or_else(|| {
            CcsdError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed after an earlier refusal",
            ))
        })?;
        let request = request(new_request_id()?, message);
        write_frame(stream, &request)?;
        let reply = read_reply(stream)?;
        answer(&request.request_id, reply)
    }
}

/// A blocking connect to the Unix socket at `path` that gives up after `timeout`. Linux holds such a connect while
/// the listener's backlog is full, for as long as the socket's `SO_SNDTIMEO` says. A path with a NUL byte is
/// refused, as `std` refuses it: `socket2` copies the bytes as they are, so the kernel would cut the path at the
/// NUL, or take a leading one as an abstract socket's name.
fn connect_within(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "paths must not contain null bytes",
        ));
    }
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_write_timeout(Some(timeout))?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    Ok(UnixStream::from(std::os::fd::OwnedFd::from(socket)))
}

/// Whether `signature` is a low-S ES256 signature of the release manifest `manifest` by `public_key`, the 65-byte
/// SEC1 point CCSD answers. The signed bytes are [`melt_web_bundle::signed_bytes`], the same the web bundle's own
/// verifier rebuilds. It checks the signature only: parse the manifest before trusting a field of it.
pub fn verify_release_manifest(
    public_key: &[u8; PUBLIC_KEY_LEN],
    manifest: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> bool {
    let (Ok(key), Ok(signature)) = (
        VerifyingKey::from_sec1_bytes(public_key),
        Signature::from_slice(signature),
    ) else {
        return false;
    };
    // A high S is the second encoding of one signature. CCSD never makes one.
    signature.normalize_s() == signature && key.verify(&signed_bytes(manifest), &signature).is_ok()
}

fn bind_scram_verifier(
    session: [u8; 16],
    s: &SessionRequest,
    variable: &str,
    path: &str,
) -> Message {
    Message::WatcherSessionBindScramVerifier {
        session_id: session,
        domain: s.domain.clone(),
        deployment: s.deployment.clone(),
        service_id: s.service_id,
        generation: s.generation,
        incarnation_id: s.incarnation_id,
        digest: s.digest,
        nonce: s.nonce,
        variable: variable.to_string(),
        path: path.to_string(),
    }
}

fn new_request_id() -> Result<RequestId, CcsdError> {
    let mut request_id = RequestId::default();
    getrandom::fill(&mut request_id)
        .map_err(|_| CcsdError::Io(io::Error::other("no randomness for a request ID")))?;
    Ok(request_id)
}

fn request(request_id: RequestId, message: Message) -> Frame {
    Frame {
        request_id,
        message,
    }
}

/// Read one reply frame. `ccsd-protocol` checks the length, the codec, and the message schema.
fn read_reply<R: Read>(reader: &mut R) -> Result<Frame, CcsdError> {
    read_frame(reader).map_err(|e| match e {
        ReadError::Io(e) => CcsdError::Io(e),
        ReadError::Decode(e) => CcsdError::Protocol(e.to_string()),
    })
}

/// Turn a reply into the answer to `request_id`. An `Error` is checked first, because the daemon sends
/// the all-zero request ID when it could not decode the request.
fn answer(request_id: &RequestId, reply: Frame) -> Result<Message, CcsdError> {
    if let Message::Error(code) = reply.message {
        return Err(CcsdError::Refused(code));
    }
    if let Message::RuntimeRefused { code, reason } = reply.message {
        return Err(CcsdError::RuntimeRefused { code, reason });
    }
    if reply.request_id != *request_id {
        return Err(protocol("reply answers another request"));
    }
    Ok(reply.message)
}

fn version(reply: Message, what: &str) -> Result<u64, CcsdError> {
    match reply {
        Message::VaultVersion { version } => Ok(version),
        _ => Err(CcsdError::Protocol(format!(
            "{what} did not get VaultVersion"
        ))),
    }
}

impl CcsdError {
    /// The refusal CCSD gives `VaultInit` when a vault exists already, so a caller that only needs one can go on.
    pub fn is_vault_exists(&self) -> bool {
        matches!(self, CcsdError::RuntimeRefused { reason, .. } if reason.contains("Exists"))
    }

    /// The refusal CCSD gives `VaultImportNew` when the path holds an active version.
    pub fn is_already_imported(&self) -> bool {
        matches!(self, CcsdError::RuntimeRefused { reason, .. } if reason == "Vault(AlreadyImported)")
    }
}

fn import_new(owner_uid: u32, path: &str, tier: u8, provider: &str, material: &[u8]) -> Message {
    Message::VaultImportNew {
        owner_uid,
        path: path.to_string(),
        tier,
        provider: provider.to_string(),
        material: ccsd_protocol::SecretBytes::new(material.to_vec()),
    }
}

fn key_info(reply: Message) -> Result<KeyInfo, CcsdError> {
    match reply {
        Message::KeyInfo { key_id, public_key } => Ok(KeyInfo { key_id, public_key }),
        _ => Err(protocol("expected KeyInfo")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid() -> RequestId {
        core::array::from_fn(|i| i as u8)
    }

    /// The `Ping` example pinned in ccsd's protocol docs, byte for byte.
    #[test]
    fn golden_ping_matches_ccsd() {
        let mut expected = vec![0x00, 0x00, 0x00, 0x16, 0x84, 0x01, 0x01, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x41, 0x01]);
        assert_eq!(request(rid(), Message::Ping(vec![1])).encode(), expected);
    }

    #[test]
    fn golden_key_sign_is_canonical() {
        let frame = request(
            rid(),
            Message::KeySign {
                key_id: [9; KEY_ID_LEN],
                message: b"m".to_vec(),
            },
        )
        .encode();
        // array(4), 1, 19, bytes(16) request ID, array(2) [bytes(16) key ID, bytes(1) "m"]
        let mut expected = vec![0x84, 0x01, 0x13, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x82, 0x50]);
        expected.extend([9u8; 16]);
        expected.extend([0x41, b'm']);
        assert_eq!(&frame[4..], &expected[..]);
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            expected.len()
        );
    }

    /// The verifier request is ccsd wire type 68 with the path alone: nothing in it names this process.
    #[test]
    fn golden_scram_verifier_release_is_type_68_with_the_path_alone() {
        let frame = request(rid(), Message::ScramVerifierRelease { path: "/p".into() }).encode();
        // array(4), 1, uint 68, bytes(16) request ID, array(1) [text(2) "/p"]
        let mut expected = vec![0x84, 0x01, 0x18, 0x44, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x81, 0x62, b'/', b'p']);
        assert_eq!(&frame[4..], &expected[..]);
    }

    /// The hash request is ccsd wire type 73 with the path alone: nothing in it names this process.
    #[test]
    fn golden_password_hash_release_is_type_73_with_the_path_alone() {
        let frame = request(rid(), Message::PasswordHashRelease { path: "/p".into() }).encode();
        // array(4), 1, uint 73, bytes(16) request ID, array(1) [text(2) "/p"]
        let mut expected = vec![0x84, 0x01, 0x18, 0x49, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x81, 0x62, b'/', b'p']);
        assert_eq!(&frame[4..], &expected[..]);
    }

    /// The first-import request is ccsd wire type 70: the owner, path, tier, provider and material, in that order.
    #[test]
    fn golden_vault_import_new_is_type_70() {
        let frame = request(rid(), import_new(7, "/p", 1, "q", b"")).encode();
        // array(4), 1, uint 70, bytes(16) request ID, array(5) [7, text "/p", 1, text "q", bytes(0)]
        let mut expected = vec![0x84, 0x01, 0x18, 0x46, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x85, 0x07, 0x62, b'/', b'p', 0x01, 0x61, b'q', 0x40]);
        assert_eq!(&frame[4..], &expected[..]);
    }

    /// The static secret request is ccsd wire type 59 with the path alone: nothing in it names this process.
    #[test]
    fn golden_secret_release_is_type_59_with_the_path_alone() {
        let frame = request(rid(), Message::SecretRelease { path: "/p".into() }).encode();
        // array(4), 1, uint 59, bytes(16) request ID, array(1) [text(2) "/p"]
        let mut expected = vec![0x84, 0x01, 0x18, 0x3b, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x81, 0x62, b'/', b'p']);
        assert_eq!(&frame[4..], &expected[..]);
    }

    fn session_request() -> SessionRequest {
        SessionRequest {
            domain: "d".into(),
            deployment: "e".into(),
            service_id: [1; 16],
            generation: 2,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
            path: "/p".into(),
            tier: 1,
            local_lifetime_secs: 60,
            destination: None,
        }
    }

    /// The verifier bind is ccsd wire type 75: the eight fields of the watcher bind, then the variable and the path.
    /// Only names: nothing in it names this process or carries a value.
    #[test]
    fn golden_watcher_session_bind_scram_verifier_is_type_75_with_names_only() {
        let frame = request(
            rid(),
            bind_scram_verifier([5; 16], &session_request(), "V", "/p"),
        )
        .encode();
        // array(4), 1, uint 75, bytes(16) request ID, array(10) [bytes(16) session, text "d", text "e",
        // bytes(16) service, 2, bytes(16) incarnation, bytes(32) digest, bytes(16) nonce, text "V", text "/p"]
        let mut expected = vec![0x84, 0x01, 0x18, 0x4b, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x8a, 0x50]);
        expected.extend([5u8; 16]);
        expected.extend([0x61, b'd', 0x61, b'e', 0x50]);
        expected.extend([1u8; 16]);
        expected.extend([0x02, 0x50]);
        expected.extend([2u8; 16]);
        expected.extend([0x58, 0x20]);
        expected.extend([4u8; 32]);
        expected.push(0x50);
        expected.extend([3u8; 16]);
        expected.extend([0x61, b'V', 0x62, b'/', b'p']);
        assert_eq!(&frame[4..], &expected[..]);
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            expected.len()
        );
    }

    /// The call over a socket pair: the daemon's side reads the request's exact bytes and answers. `ControlOk` is
    /// success and `RuntimeRefused` is the refusal by name; nothing else comes back.
    #[test]
    fn the_verifier_bind_returns_only_success_or_the_refusal() {
        for reply in [
            Message::ControlOk,
            Message::RuntimeRefused {
                code: 4,
                reason: "Policy(NoApplicableAllow)".into(),
            },
        ] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let daemon = std::thread::spawn(move || {
                let mut theirs = theirs;
                let got = read_frame(&mut theirs).unwrap();
                assert_eq!(
                    got.message,
                    bind_scram_verifier([5; 16], &session_request(), "V", "/p")
                );
                write_frame(
                    &mut theirs,
                    &Frame {
                        request_id: got.request_id,
                        message: reply,
                    },
                )
                .unwrap();
            });
            let mut client = CcsdClient { stream: Some(ours) };
            let got =
                client.watcher_session_bind_scram_verifier([5; 16], &session_request(), "V", "/p");
            daemon.join().unwrap();
            match got {
                Ok(()) => assert!(client.stream.is_some()),
                Err(CcsdError::RuntimeRefused { code, reason }) => {
                    assert_eq!((code, reason.as_str()), (4, "Policy(NoApplicableAllow)"));
                    // A refusal closes the client.
                    assert!(client.stream.is_none());
                }
                Err(e) => panic!("unexpected {e}"),
            }
        }
    }

    /// A daemon that accepts nothing and whose backlog is full holds a Unix connect. The client gives up at its
    /// timeout. The connect runs on a thread of its own, so an unbounded one fails this test by name.
    #[test]
    fn a_connect_to_a_daemon_that_accepts_nothing_gives_up_at_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        listener
            .bind(&socket2::SockAddr::unix(&path).unwrap())
            .unwrap();
        listener.listen(0).unwrap();
        // With a backlog of 0, Linux queues one connection and holds the next.
        let _queued = CcsdClient::connect(&path, Duration::from_millis(200)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(CcsdClient::connect(&path, Duration::from_millis(200)).map(|_| ()))
        });
        let got = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the connect did not return");
        assert!(
            matches!(&got, Err(CcsdError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock),
            "{got:?}"
        );
    }

    /// A NUL byte would cut the path to a socket that listens, or name an abstract socket. Both are refused, as
    /// `std` refuses them, and neither listener gets a connection.
    #[test]
    fn a_path_with_a_nul_byte_is_refused_and_reaches_no_socket() {
        let dir = tempfile::tempdir().unwrap();
        let cut = dir.path().join("s");
        let name = format!("\0melt-ccsd-nul-{}", std::process::id());
        let abstract_name = Path::new(std::ffi::OsStr::from_bytes(name.as_bytes()));
        let listen = |path: &Path| {
            let s =
                socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
            s.bind(&socket2::SockAddr::unix(path).unwrap()).unwrap();
            s.listen(4).unwrap();
            s.set_nonblocking(true).unwrap();
            s
        };
        let listeners = [listen(&cut), listen(abstract_name)];
        let mut interior = cut.clone().into_os_string();
        interior.push("\0x");
        for path in [Path::new(&interior), abstract_name] {
            match CcsdClient::connect(path, Duration::from_secs(5)) {
                Err(CcsdError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput),
                Err(e) => panic!("{path:?}: unexpected {e}"),
                Ok(_) => panic!("{path:?} connected"),
            }
        }
        for listener in &listeners {
            let got = listener.accept().map(|_| ());
            assert_eq!(got.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }
    }

    #[test]
    fn replies_are_checked() {
        // An Error with the all-zero request ID is still a typed refusal.
        let refusal = request([0; 16], Message::Error(Refusal::UnknownKey)).encode();
        let reply = read_reply(&mut &refusal[..]).unwrap();
        assert!(matches!(
            answer(&rid(), reply),
            Err(CcsdError::Refused(Refusal::UnknownKey))
        ));

        // A good reply to another request is refused.
        let pong = request([0; 16], Message::Pong(vec![1])).encode();
        let reply = read_reply(&mut &pong[..]).unwrap();
        assert!(matches!(answer(&rid(), reply), Err(CcsdError::Protocol(_))));

        // A reply to this request passes.
        let pong = request(rid(), Message::Pong(vec![1])).encode();
        let reply = read_reply(&mut &pong[..]).unwrap();
        assert_eq!(answer(&rid(), reply).unwrap(), Message::Pong(vec![1]));

        // Trailing bytes inside the payload fail to decode.
        let mut trailing = pong.clone();
        trailing.push(0);
        let len = (trailing.len() - 4) as u32;
        trailing[..4].copy_from_slice(&len.to_be_bytes());
        assert!(matches!(
            read_reply(&mut &trailing[..]),
            Err(CcsdError::Protocol(_))
        ));

        // An error code outside CCSD's registry is a protocol error, not a refusal.
        let mut unknown = request([0; 16], Message::Error(Refusal::Unavailable)).encode();
        let last = unknown.len() - 1;
        assert_eq!(unknown[last], 0x08);
        unknown[last] = 0x09;
        assert!(matches!(
            read_reply(&mut &unknown[..]),
            Err(CcsdError::Protocol(_))
        ));
    }
}
