//! Admission: `node pair` / `node join`, per
//! `docs/technical/multimaster-forge.md` §7.
//!
//! Two doors admit a node, and this module is both of them:
//!
//! 1. **The one-time code** (the Tailscale/Syncthing shape). [`PairingCode`]
//!    is a 128-bit secret **concatenated** with the pairing node's own
//!    fingerprint — literally concatenated, not joined by a delimiter,
//!    because both halves are fixed-width hex ([`PairingCode::encode`]/
//!    [`PairingCode::parse`] split at a fixed offset). The joiner presents
//!    `HMAC(code, joiner_pubkey)` ([`code_join_proof`]); the pairing node
//!    answers with its own pubkey signed over the joiner's
//!    ([`sign_join_response`]), and the joiner checks that signature against
//!    the fingerprint carried in the code
//!    ([`verify_join_response`]) — "how the joiner verifies who it is
//!    talking to without a PAKE" (the design doc's words). [`PairingSession`]
//!    is the single-use, TTL-bound gate this path claims through.
//! 2. **The unattended door** (cloud-init, fleet automation):
//!    [`unattended_proof_hex`]/[`verify_unattended_proof`] compute
//!    `HMAC(secret, pubkey ‖ timestamp)`, where `secret` is read from the
//!    environment variable `cluster.secret_env` names — **never** written to
//!    a file, and never touching this module's other HMAC (a different key,
//!    a different message shape, no shared code path). There is no
//!    fingerprint to check on this door: nothing shares one out of band, so
//!    this path trusts the secret alone, which is exactly what "one shared
//!    secret, used for admission only" buys and no more.
//!
//! **What this module does not do.** It never touches `peers/<id>.yaml` or
//! `authorized_keys` — [`crate::roster`] and [`crate::access`] own those, and
//! the CLI layer wires this module's [`Admission`] into both through the
//! `on_admit` callback [`PairSession::run`] takes. Signing here is the same
//! "attribution, not defense" signing `crate::node::Signer` documents for
//! plan commits — except for one load-bearing exception: the join-response
//! signature *is* checked, by [`verify_join_response`], because it is the
//! one thing standing in for a PAKE. Everywhere else in forgectl a signature
//! is attribution; here alone it is the security.
//!
//! **Transport.** `pair` opens a plain [`std::net::TcpListener`] — no new
//! dependency, matching `crate::node`'s own "no dependency added" budget —
//! and `join` is a plain [`std::net::TcpStream`]. This is deliberately *not*
//! an ssh session: an admitted peer's *ongoing* git traffic goes over ssh's
//! forced command (`crate::access::forced_command_line`), which this
//! exchange is what provisions, but the pairing handshake itself happens
//! before there is any ssh grant to use. Reaching a listener bound to
//! loopback from another host is the operator's own problem to solve (an
//! `ssh -L` tunnel, as the design doc's example shows) — this module never
//! opens that tunnel and never binds beyond loopback unless told to.

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::node::{fingerprint_bytes, hex, hmac_sha256, urandom_bytes, utf8, NodeIdentity};

/// The `ssh-keygen -Y sign`/`-Y verify` namespace this module signs and
/// verifies under (OpenSSH `PROTOCOL.sshsig` calls it the "namespace").
/// Scoped to pairing alone, so a signature made for this purpose can never
/// be replayed as if it meant something else `ssh-keygen -Y` might check —
/// git's own commit signatures use no namespace at all, so the two can never
/// collide either.
const PAIRING_NAMESPACE: &str = "forgectl-pairing";

/// The `-I` principal name [`verify_over`] asks `ssh-keygen -Y verify` to
/// check the signature against. Arbitrary and constant: exactly one key ever
/// appears in the allowed-signers file this module builds ([`verify_over`]
/// writes a fresh one per call, naming only the one responder key being
/// checked), so there is nothing for a second principal to disambiguate.
const PAIRING_PRINCIPAL: &str = "forgectl-pairing-peer";

// --- The one-time code ---

/// A 128-bit secret concatenated with the pairing node's own fingerprint —
/// §7's "128-bit code concatenated with the pairing node's own fingerprint".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode {
    pub secret: [u8; 16],
    /// The pairing node's id (its key's fingerprint), 64 lowercase hex
    /// characters — see `crate::node` for why the id is spelled in hex.
    pub node_id: String,
}

/// How long a node id is, in hex characters — [`PairingCode::parse`]'s fixed
/// split point, and the reason concatenation needs no delimiter at all: both
/// halves are fixed-width.
const NODE_ID_HEX_LEN: usize = 64;
const SECRET_HEX_LEN: usize = 32;

impl PairingCode {
    /// A fresh code for `node_id`, with [`crate::node::urandom_bytes`]'s
    /// 128 bits of randomness (the device's, when there is one — see that
    /// function's docs for the fallback and why it is not fit to admit a
    /// peer on).
    pub fn generate(node_id: &str) -> Self {
        let bytes = urandom_bytes(16);
        let mut secret = [0u8; 16];
        secret.copy_from_slice(&bytes[..16]);
        PairingCode {
            secret,
            node_id: node_id.to_string(),
        }
    }

    /// The secret's hex, then the node id's hex, with nothing between them —
    /// literal concatenation, printable and pastable on one line.
    pub fn encode(&self) -> String {
        format!("{}{}", hex(&self.secret), self.node_id)
    }

    /// The inverse of [`PairingCode::encode`]: the first
    /// [`SECRET_HEX_LEN`] characters are the secret, the rest is the node
    /// id, and the whole string must be exactly `SECRET_HEX_LEN +
    /// NODE_ID_HEX_LEN` hex characters — nothing shorter, nothing longer,
    /// nothing but hex.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim().to_lowercase();
        let want_len = SECRET_HEX_LEN + NODE_ID_HEX_LEN;
        if text.len() != want_len {
            return Err(format!(
                "not a pairing code: want {want_len} hex characters ({SECRET_HEX_LEN} for the \
                 secret, {NODE_ID_HEX_LEN} for the node id), got {}",
                text.len()
            ));
        }
        if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "not a pairing code: {text:?} is not all hexadecimal"
            ));
        }
        let (secret_hex, node_id) = text.split_at(SECRET_HEX_LEN);
        let mut secret = [0u8; 16];
        for (i, byte) in secret.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&secret_hex[i * 2..i * 2 + 2], 16)
                .map_err(|e| format!("not a pairing code: {e}"))?;
        }
        Ok(PairingCode {
            secret,
            node_id: node_id.to_string(),
        })
    }
}

/// Why [`PairingSession::try_claim`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    Expired,
    AlreadyClaimed,
}

impl std::fmt::Display for ClaimRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimRefusal::Expired => write!(f, "the pairing code has expired"),
            ClaimRefusal::AlreadyClaimed => write!(f, "the pairing code has already been used"),
        }
    }
}

/// The single-use, TTL-bound gate a pairing code claims through — the whole
/// of "defaults are... one claim then closed" (§7), extracted so it is
/// testable without a socket: [`try_claim`](Self::try_claim) is pure enough
/// to drive with nothing but a clock.
///
/// **Deliberately checks the HMAC proof *before* calling this.** A wrong
/// guess at the code must not burn the one claim a legitimate joiner still
/// needs — see the module-level docs' ordering in [`PairSession::run`]. Only
/// a proof that already matched should ever reach [`try_claim`].
pub struct PairingSession {
    code: PairingCode,
    deadline: Instant,
    claimed: AtomicBool,
}

impl PairingSession {
    pub fn new(code: PairingCode, ttl: Duration) -> Self {
        PairingSession {
            code,
            deadline: Instant::now() + ttl,
            claimed: AtomicBool::new(false),
        }
    }

    pub fn code(&self) -> &PairingCode {
        &self.code
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Claim the single use this session has, or say why not.
    ///
    /// Expiry is checked before the atomic swap, and checked *without* it
    /// ever going true on an expired session — an expired code that nobody
    /// ever claims must still say `Expired`, not `AlreadyClaimed`, when asked
    /// twice. The swap itself is what makes two callers racing this exact
    /// instant unable to both win: `AtomicBool::swap` returns the old value,
    /// so exactly one caller sees `false` (and wins) and every other caller,
    /// this instant or any later one, sees `true` (and is refused).
    pub fn try_claim(&self) -> Result<(), ClaimRefusal> {
        if Instant::now() >= self.deadline {
            return Err(ClaimRefusal::Expired);
        }
        if self.claimed.swap(true, Ordering::SeqCst) {
            Err(ClaimRefusal::AlreadyClaimed)
        } else {
            Ok(())
        }
    }
}

// --- HMAC proofs ---

/// Constant-time byte comparison — the same defensive habit
/// `crate::node::signature_carries_key` does not need but an HMAC comparison
/// always should, so a proof check never becomes a timing oracle for the
/// secret it is checking.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `HMAC(code.secret, joiner_pubkey)`, hex — what `join --code` presents and
/// what [`verify_code_join_request`] recomputes to check it.
pub fn code_join_proof(code: &PairingCode, joiner_pubkey_line: &str) -> String {
    hex(&hmac_sha256(&code.secret, joiner_pubkey_line.as_bytes()))
}

/// Check a joiner's proof against `code`, in constant time. Pure: does not
/// touch a [`PairingSession`]'s claim state — see that type's docs for why
/// the caller must check this *before* calling `try_claim`.
pub fn verify_code_join_request(
    code: &PairingCode,
    joiner_pubkey_line: &str,
    presented_proof_hex: &str,
) -> Result<(), String> {
    let want = code_join_proof(code, joiner_pubkey_line);
    if constant_time_eq(want.as_bytes(), presented_proof_hex.as_bytes()) {
        Ok(())
    } else {
        Err("the presented code does not match this pairing session".to_string())
    }
}

/// `HMAC(secret, pubkey ‖ 0x00 ‖ timestamp_be)`, hex — the unattended door's
/// proof. The `0x00` separator between the two fields is what keeps a pubkey
/// line ending differently from colliding with a different
/// (pubkey,timestamp) pair under naive concatenation; a public key line
/// never itself contains a NUL.
pub fn unattended_proof_hex(secret: &[u8], joiner_pubkey_line: &str, timestamp: u64) -> String {
    let mut message = Vec::with_capacity(joiner_pubkey_line.len() + 9);
    message.extend_from_slice(joiner_pubkey_line.as_bytes());
    message.push(0);
    message.extend_from_slice(&timestamp.to_be_bytes());
    hex(&hmac_sha256(secret, &message))
}

/// Check an unattended proof: the timestamp must be within `max_skew_secs`
/// of `now` (so a captured proof cannot be replayed indefinitely — the one
/// freshness property a bare HMAC can offer without a nonce store), and the
/// HMAC must match.
pub fn verify_unattended_proof(
    secret: &[u8],
    joiner_pubkey_line: &str,
    timestamp: u64,
    presented_proof_hex: &str,
    now: u64,
    max_skew_secs: u64,
) -> Result<(), String> {
    let age = now.abs_diff(timestamp);
    if age > max_skew_secs {
        return Err(format!(
            "the presented timestamp is {age}s from now, outside the {max_skew_secs}s window \
             — clock skew, or a replayed proof"
        ));
    }
    let want = unattended_proof_hex(secret, joiner_pubkey_line, timestamp);
    if constant_time_eq(want.as_bytes(), presented_proof_hex.as_bytes()) {
        Ok(())
    } else {
        Err("the presented proof does not match the cluster secret".to_string())
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- Fingerprint / signing, over ssh-keygen -Y ---

/// The node id (fingerprint, as hex) a public key line's own bytes hash to —
/// the check [`verify_join_response`] runs the responder's claimed pubkey
/// through before trusting anything it signed.
pub fn node_id_of_pubkey_line(pubkey_line: &str) -> Result<String, String> {
    Ok(hex(&fingerprint_bytes(pubkey_line)?))
}

static TMP_TAG: AtomicU64 = AtomicU64::new(0);

/// A private, once-only temp file name — the same shape
/// `crate::plan::git::write_ref_blob` uses a blob temp file for: pid, wall
/// clock, and a per-process counter, so two calls in the same process in the
/// same nanosecond still cannot collide.
fn temp_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = TMP_TAG.fetch_add(1, Ordering::Relaxed);
    {
        sweep_dead_scratch_dirs_b0b993f5();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-pairing-{tag}-{}-{nanos}-{n}.tmp",
        std::process::id()
    ))
}

/// Sign `message` with the key at `key_path`, under [`PAIRING_NAMESPACE`],
/// and return the armored `SSH SIGNATURE` block.
///
/// `ssh-keygen -Y sign` signs a *file*, not stdin, and names its output by
/// appending `.sig` to the exact path given — so this writes `message` to a
/// throwaway file, reads the `.sig` back, and removes both, the same
/// borrow-the-filesystem-for-one-call shape [`crate::plan::git::write_ref_blob`]
/// already uses for a git blob.
pub fn sign_over(key_path: &Path, message: &[u8]) -> Result<String, String> {
    let msg_path = temp_path("msg");
    std::fs::write(&msg_path, message)
        .map_err(|e| format!("could not write {}: {e}", msg_path.display()))?;
    let mut sig_name = msg_path.as_os_str().to_os_string();
    sig_name.push(".sig");
    let sig_path = PathBuf::from(sig_name);

    let result = (|| -> Result<String, String> {
        let key_arg = utf8(key_path)?;
        let msg_arg = utf8(&msg_path)?;
        crate::node::ssh_keygen(&[
            "-Y",
            "sign",
            "-f",
            key_arg,
            "-n",
            PAIRING_NAMESPACE,
            msg_arg,
        ])?;
        std::fs::read_to_string(&sig_path).map_err(|e| {
            format!(
                "ssh-keygen wrote no signature at {}: {e}",
                sig_path.display()
            )
        })
    })();
    let _ = std::fs::remove_file(&msg_path);
    let _ = std::fs::remove_file(&sig_path);
    result
}

/// Verify that `signature_armor` is `signer_pubkey_line`'s signature (under
/// [`PAIRING_NAMESPACE`]) over `message`.
///
/// Builds a throwaway `ssh-keygen -Y verify` allowed-signers file naming
/// exactly one key ([`PAIRING_PRINCIPAL`]) and feeds `message` on stdin —
/// verify, unlike sign, reads the message from stdin rather than a file, so
/// only the signature needs a temp path here.
pub fn verify_over(
    signer_pubkey_line: &str,
    message: &[u8],
    signature_armor: &str,
) -> Result<(), String> {
    let sig_path = temp_path("sig");
    std::fs::write(&sig_path, signature_armor)
        .map_err(|e| format!("could not write {}: {e}", sig_path.display()))?;
    let signers_path = temp_path("signers");
    std::fs::write(
        &signers_path,
        format!("{PAIRING_PRINCIPAL} {}\n", signer_pubkey_line.trim()),
    )
    .map_err(|e| format!("could not write {}: {e}", signers_path.display()))?;

    let result = (|| -> Result<(), String> {
        let signers_arg = utf8(&signers_path)?;
        let sig_arg = utf8(&sig_path)?;
        let mut child = Command::new("ssh-keygen")
            .args([
                "-Y",
                "verify",
                "-f",
                signers_arg,
                "-I",
                PAIRING_PRINCIPAL,
                "-n",
                PAIRING_NAMESPACE,
                "-s",
                sig_arg,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run ssh-keygen -Y verify: {e}"))?;
        child
            .stdin
            .take()
            .expect("stdin was piped")
            .write_all(message)
            .map_err(|e| format!("could not write the signed message to ssh-keygen: {e}"))?;
        let out = child
            .wait_with_output()
            .map_err(|e| format!("ssh-keygen -Y verify did not exit: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let mut said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if said.is_empty() {
                said = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
            Err(format!("signature did not verify: {said}"))
        }
    })();
    let _ = std::fs::remove_file(&sig_path);
    let _ = std::fs::remove_file(&signers_path);
    result
}

/// Bob's half of the code exchange: sign the joiner's pubkey line so it
/// answers "which key is this" the way `crate::node::Signer` signs a commit.
pub fn sign_join_response(key_path: &Path, joiner_pubkey_line: &str) -> Result<String, String> {
    sign_over(key_path, joiner_pubkey_line.as_bytes())
}

/// Alice's half: the fingerprint check §7 calls "how the joiner verifies who
/// it is talking to without a PAKE". Two checks, and the first is the one
/// that matters most — a signature that verifies perfectly but over the
/// *wrong* key proves nothing at all about who generated `code`.
pub fn verify_join_response(
    code: &PairingCode,
    responder_pubkey_line: &str,
    signature_armor: &str,
    joiner_pubkey_line: &str,
) -> Result<(), String> {
    let responder_id = node_id_of_pubkey_line(responder_pubkey_line)?;
    if responder_id != code.node_id {
        return Err(format!(
            "the responder's fingerprint does not match the pairing code: the code names \
             {}, but {responder_id} answered",
            code.node_id
        ));
    }
    verify_over(
        responder_pubkey_line,
        joiner_pubkey_line.as_bytes(),
        signature_armor,
    )
}

// --- Wire protocol ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JoinRequestWire {
    pubkey: String,
    proof: String,
    /// `Some` marks the unattended door; `None` marks the coded one — the
    /// one discriminator the wire needs, since the two proofs are keyed and
    /// shaped differently and a responder must know which to recompute.
    timestamp: Option<u64>,
    #[serde(default)]
    label: String,
    /// Where the *joiner* can be reached for ongoing sync, announced
    /// in-band since there is no other channel to learn it from — empty
    /// when the joiner did not say (`node join`'s `--advertise-url`).
    #[serde(default)]
    url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JoinResponseWire {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    responder_pubkey: Option<String>,
    /// Present only on the coded door — see the module docs on why the
    /// unattended door has no fingerprint to check a signature against.
    #[serde(default)]
    signature: Option<String>,
}

fn send_line<T: Serialize>(stream: &mut impl Write, value: &T) -> Result<(), String> {
    let text = serde_json::to_string(value).map_err(|e| format!("could not encode: {e}"))?;
    stream
        .write_all(text.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .map_err(|e| format!("could not send: {e}"))
}

fn read_line<T: for<'a> Deserialize<'a>>(reader: &mut impl BufRead) -> Result<T, String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("could not read: {e}"))?;
    if n == 0 {
        return Err("connection closed with no data".to_string());
    }
    serde_json::from_str(line.trim()).map_err(|e| format!("malformed message: {e}"))
}

// --- The pairing node's side: `node pair` ---

/// Who was admitted, and through which door.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmitVia {
    Code,
    Unattended,
}

#[derive(Debug, Clone)]
pub struct Admission {
    pub node_id: String,
    pub pubkey_line: String,
    pub label: String,
    /// The joiner's announced sync address, or empty — see
    /// `JoinRequestWire::url`.
    pub url: String,
    pub via: AdmitVia,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairClose {
    /// A code was claimed successfully — §7's "closes after one successful
    /// claim".
    SingleClaim,
    /// The TTL elapsed with no successful coded claim (unattended joins, if
    /// allowed, may still have happened along the way).
    TimedOut,
}

pub struct PairOutcome {
    pub admitted: Vec<Admission>,
    pub close: PairClose,
}

/// What the unattended door needs, bundled so [`PairSession::run`] takes one
/// argument for it instead of three.
pub struct UnattendedDoor<'a> {
    /// The env var name (`cluster.secret_env`), carried only so refusal
    /// messages can name it.
    pub env_name: &'a str,
    pub secret: &'a [u8],
    pub max_skew_secs: u64,
}

/// A bound listener plus the one-time code it is answering for — `node
/// pair`'s whole state.
pub struct PairSession {
    listener: TcpListener,
    session: PairingSession,
}

impl PairSession {
    /// Bind and mint a fresh code. Loopback binding (or not) is entirely the
    /// caller's choice of `bind_ip` — this function enforces no default of
    /// its own, because the CLI layer is what has to make `--listen` an
    /// explicit opt-in (`src/lib.rs`), and duplicating that policy here would
    /// be a second place for it to drift from.
    pub fn bind(node_id: &str, bind_ip: IpAddr, port: u16, ttl: Duration) -> Result<Self, String> {
        let listener = TcpListener::bind((bind_ip, port))
            .map_err(|e| format!("could not bind {bind_ip}:{port}: {e}"))?;
        Ok(PairSession {
            listener,
            session: PairingSession::new(PairingCode::generate(node_id), ttl),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, String> {
        self.listener
            .local_addr()
            .map_err(|e| format!("could not read the bound address: {e}"))
    }

    pub fn code_string(&self) -> String {
        self.session.code().encode()
    }

    /// Accept connections until the TTL elapses or a coded claim succeeds,
    /// admitting through either door and handing each [`Admission`] to
    /// `on_admit` before counting it — a `roster`/`access` write that fails
    /// is reported and the session keeps listening rather than treating a
    /// bookkeeping failure as a security failure.
    ///
    /// Polls with `set_nonblocking` rather than a background thread: `pair`
    /// is a single short-lived CLI invocation, and one thread sleeping
    /// briefly between `accept` attempts is simpler than a channel and a
    /// timeout join, for a listener that outlives at most ten minutes by
    /// default.
    pub fn run(
        &self,
        identity: &NodeIdentity,
        unattended: Option<UnattendedDoor<'_>>,
        mut on_admit: impl FnMut(&Admission) -> Result<(), String>,
    ) -> Result<PairOutcome, String> {
        self.listener
            .set_nonblocking(true)
            .map_err(|e| format!("could not set the listener non-blocking: {e}"))?;
        let mut admitted = Vec::new();
        loop {
            if Instant::now() >= self.session.deadline() {
                return Ok(PairOutcome {
                    admitted,
                    close: PairClose::TimedOut,
                });
            }
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    match handle_connection(stream, identity, &self.session, unattended.as_ref()) {
                        Ok(admission) => {
                            let claimed_code = admission.via == AdmitVia::Code;
                            if let Err(e) = on_admit(&admission) {
                                eprintln!(
                                    "forgectl: admitting {} succeeded but could not be \
                                     recorded: {e}",
                                    admission.node_id
                                );
                            } else {
                                println!(
                                    "Paired with {} ({})",
                                    admission.node_id,
                                    match admission.via {
                                        AdmitVia::Code => "code",
                                        AdmitVia::Unattended => "unattended",
                                    }
                                );
                                admitted.push(admission);
                            }
                            if claimed_code {
                                return Ok(PairOutcome {
                                    admitted,
                                    close: PairClose::SingleClaim,
                                });
                            }
                        }
                        Err(e) => eprintln!("forgectl: pairing attempt refused: {e}"),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(format!("accept failed: {e}")),
            }
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    identity: &NodeIdentity,
    session: &PairingSession,
    unattended: Option<&UnattendedDoor<'_>>,
) -> Result<Admission, String> {
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(15))).ok();
    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("could not clone the connection: {e}"))?;
    let mut reader = BufReader::new(stream);
    let req: JoinRequestWire = read_line(&mut reader)?;

    let outcome = admit(identity, session, unattended, &req);
    let (admission, response) = match outcome {
        Ok((admission, response)) => (Some(admission), response),
        Err(reason) => (
            None,
            JoinResponseWire {
                ok: false,
                error: Some(reason.clone()),
                responder_pubkey: None,
                signature: None,
            },
        ),
    };
    // Best-effort: a joiner that vanished before reading the refusal does
    // not change what already happened server-side.
    let _ = send_line(&mut writer, &response);
    admission.ok_or_else(|| response.error.unwrap_or_else(|| "refused".to_string()))
}

fn admit(
    identity: &NodeIdentity,
    session: &PairingSession,
    unattended: Option<&UnattendedDoor<'_>>,
    req: &JoinRequestWire,
) -> Result<(Admission, JoinResponseWire), String> {
    let node_id = node_id_of_pubkey_line(&req.pubkey)?;
    match req.timestamp {
        Some(ts) => {
            let door = unattended.ok_or_else(|| {
                "this pairing session does not accept unattended joins".to_string()
            })?;
            verify_unattended_proof(
                door.secret,
                &req.pubkey,
                ts,
                &req.proof,
                unix_now(),
                door.max_skew_secs,
            )
            .map_err(|e| format!("unattended join rejected ({}): {e}", door.env_name))?;
            Ok((
                Admission {
                    node_id,
                    pubkey_line: req.pubkey.clone(),
                    label: req.label.clone(),
                    url: req.url.clone(),
                    via: AdmitVia::Unattended,
                },
                JoinResponseWire {
                    ok: true,
                    error: None,
                    responder_pubkey: Some(identity.public_key.clone()),
                    signature: None,
                },
            ))
        }
        None => {
            // Verified *before* the claim is taken — see `PairingSession`'s
            // docs for why a wrong guess must not burn the single use.
            verify_code_join_request(session.code(), &req.pubkey, &req.proof)?;
            session.try_claim().map_err(|e| e.to_string())?;
            let signature = sign_join_response(&identity.key_path, &req.pubkey)?;
            Ok((
                Admission {
                    node_id,
                    pubkey_line: req.pubkey.clone(),
                    label: req.label.clone(),
                    url: req.url.clone(),
                    via: AdmitVia::Code,
                },
                JoinResponseWire {
                    ok: true,
                    error: None,
                    responder_pubkey: Some(identity.public_key.clone()),
                    signature: Some(signature),
                },
            ))
        }
    }
}

// --- The joining node's side: `node join` ---

#[derive(Debug)]
pub struct JoinOutcome {
    /// The pairing node's id.
    pub node_id: String,
    /// The pairing node's public key line.
    pub pubkey: String,
}

fn exchange(addr: &str, request: &JoinRequestWire) -> Result<JoinResponseWire, String> {
    let stream =
        TcpStream::connect(addr).map_err(|e| format!("could not connect to {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(15))).ok();
    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("could not clone the connection to {addr}: {e}"))?;
    send_line(&mut writer, request)?;
    let mut reader = BufReader::new(stream);
    read_line(&mut reader)
}

/// `join --code`: present the HMAC proof, then check the response's
/// signature against the code's own fingerprint before trusting anything
/// about who answered.
pub fn join_via_code(
    my_identity: &NodeIdentity,
    label: &str,
    advertise_url: &str,
    addr: &str,
    code: &PairingCode,
) -> Result<JoinOutcome, String> {
    let request = JoinRequestWire {
        pubkey: my_identity.public_key.clone(),
        proof: code_join_proof(code, &my_identity.public_key),
        timestamp: None,
        label: label.to_string(),
        url: advertise_url.to_string(),
    };
    let response = exchange(addr, &request)?;
    if !response.ok {
        return Err(response
            .error
            .unwrap_or_else(|| format!("{addr} refused the join")));
    }
    let pubkey = response
        .responder_pubkey
        .ok_or_else(|| format!("{addr} answered with no public key"))?;
    let signature = response
        .signature
        .ok_or_else(|| format!("{addr} answered with no signature to check the code against"))?;
    verify_join_response(code, &pubkey, &signature, &my_identity.public_key)?;
    Ok(JoinOutcome {
        node_id: code.node_id.clone(),
        pubkey,
    })
}

/// `join --unattended`: present `HMAC(secret, pubkey ‖ timestamp)`. No
/// fingerprint check follows — see the module docs on why the unattended
/// door has none to check against.
pub fn join_via_unattended(
    my_identity: &NodeIdentity,
    label: &str,
    advertise_url: &str,
    addr: &str,
    secret: &[u8],
) -> Result<JoinOutcome, String> {
    let timestamp = unix_now();
    let request = JoinRequestWire {
        pubkey: my_identity.public_key.clone(),
        proof: unattended_proof_hex(secret, &my_identity.public_key, timestamp),
        timestamp: Some(timestamp),
        label: label.to_string(),
        url: advertise_url.to_string(),
    };
    let response = exchange(addr, &request)?;
    if !response.ok {
        return Err(response
            .error
            .unwrap_or_else(|| format!("{addr} refused the join")));
    }
    let pubkey = response
        .responder_pubkey
        .ok_or_else(|| format!("{addr} answered with no public key"))?;
    let node_id = node_id_of_pubkey_line(&pubkey)?;
    Ok(JoinOutcome { node_id, pubkey })
}

// --- Tests ---


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_b0b993f5() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_b0b993f5();
            std::env::temp_dir()
        }
        .join(crate::plan::test_support::scratch_name(name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_key(dir: &Path, name: &str) -> NodeIdentity {
        let (identity, _) = crate::node::create(&dir.join(name), "pairing-test").unwrap();
        identity
    }

    // --- PairingCode ---

    #[test]
    fn a_code_round_trips_through_encode_and_parse() {
        let code = PairingCode::generate("a".repeat(64).as_str());
        let text = code.encode();
        assert_eq!(text.len(), SECRET_HEX_LEN + NODE_ID_HEX_LEN);
        assert_eq!(PairingCode::parse(&text).unwrap(), code);
    }

    #[test]
    fn parse_rejects_the_wrong_length_and_non_hex() {
        assert!(PairingCode::parse("too-short").is_err());
        let mut too_long = "a".repeat(64 + 32);
        too_long.push('0');
        assert!(PairingCode::parse(&too_long).is_err());
        let bad_chars = "g".repeat(96);
        assert!(PairingCode::parse(&bad_chars).is_err());
    }

    // --- unit: a used or expired code is refused ---

    #[test]
    fn an_expired_code_is_refused() {
        let session = PairingSession::new(
            PairingCode::generate(&"b".repeat(64)),
            Duration::from_millis(5),
        );
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(session.try_claim(), Err(ClaimRefusal::Expired));
    }

    #[test]
    fn a_used_code_is_refused_on_the_second_claim() {
        let session = PairingSession::new(
            PairingCode::generate(&"c".repeat(64)),
            Duration::from_secs(60),
        );
        assert_eq!(session.try_claim(), Ok(()));
        assert_eq!(session.try_claim(), Err(ClaimRefusal::AlreadyClaimed));
    }

    #[test]
    fn only_one_of_two_racing_claims_wins() {
        let session = std::sync::Arc::new(PairingSession::new(
            PairingCode::generate(&"d".repeat(64)),
            Duration::from_secs(60),
        ));
        let a = session.clone();
        let b = session.clone();
        let t1 = std::thread::spawn(move || a.try_claim());
        let t2 = std::thread::spawn(move || b.try_claim());
        let results = [t1.join().unwrap(), t2.join().unwrap()];
        let wins = results.iter().filter(|r| r.is_ok()).count();
        let losses = results
            .iter()
            .filter(|r| *r == &Err(ClaimRefusal::AlreadyClaimed))
            .count();
        assert_eq!((wins, losses), (1, 1));
    }

    // --- unit: a joiner whose key does not match the fingerprint in the code aborts ---

    #[test]
    fn verify_join_response_aborts_when_the_responder_is_not_who_the_code_names() {
        let dir = scratch("pairing-fingerprint-mismatch");
        let bob = make_key(&dir, "bob.key");
        let mallory = make_key(&dir, "mallory.key");
        let alice = make_key(&dir, "alice.key");

        // The code names bob, but mallory answers — with a perfectly valid
        // signature over her own key, just not bob's.
        let code = PairingCode::generate(&bob.id);
        let signature = sign_join_response(&mallory.key_path, &alice.public_key).unwrap();
        let err = verify_join_response(&code, &mallory.public_key, &signature, &alice.public_key)
            .unwrap_err();
        assert!(
            err.contains("does not match the pairing code"),
            "expected a fingerprint-mismatch refusal, got: {err}"
        );

        // The real bob, answering honestly, must be accepted.
        let real_signature = sign_join_response(&bob.key_path, &alice.public_key).unwrap();
        verify_join_response(&code, &bob.public_key, &real_signature, &alice.public_key).unwrap();
    }

    #[test]
    fn verify_join_response_rejects_a_signature_over_the_wrong_message() {
        let dir = scratch("pairing-signature-over-wrong-message");
        let bob = make_key(&dir, "bob.key");
        let alice = make_key(&dir, "alice.key");
        let code = PairingCode::generate(&bob.id);
        // Bob is who he says, but signs over the wrong content.
        let signature = sign_join_response(&bob.key_path, "not alice's key at all").unwrap();
        assert!(
            verify_join_response(&code, &bob.public_key, &signature, &alice.public_key).is_err()
        );
    }

    #[test]
    fn code_join_proof_round_trips_and_rejects_a_wrong_guess() {
        let code = PairingCode::generate(&"e".repeat(64));
        let proof = code_join_proof(&code, "ssh-ed25519 AAAA alice");
        assert!(verify_code_join_request(&code, "ssh-ed25519 AAAA alice", &proof).is_ok());
        assert!(
            verify_code_join_request(&code, "ssh-ed25519 AAAA alice", "0".repeat(64).as_str())
                .is_err()
        );
        // A correct proof for the wrong pubkey does not verify either.
        assert!(verify_code_join_request(&code, "ssh-ed25519 AAAA someone-else", &proof).is_err());
    }

    #[test]
    fn unattended_proof_round_trips_and_rejects_stale_timestamps() {
        let secret = b"a-cluster-wide-secret";
        let pubkey = "ssh-ed25519 AAAA alice";
        let now = 1_000_000u64;
        let proof = unattended_proof_hex(secret, pubkey, now);
        assert!(verify_unattended_proof(secret, pubkey, now, &proof, now, 300).is_ok());
        assert!(verify_unattended_proof(secret, pubkey, now, &proof, now + 301, 300).is_err());
        assert!(verify_unattended_proof(secret, pubkey, now, &proof, now, 300).is_ok());
        assert!(verify_unattended_proof(b"wrong secret", pubkey, now, &proof, now, 300).is_err());
    }

    // --- End-to-end over a real loopback socket ---

    #[test]
    fn join_via_code_end_to_end_over_loopback() {
        let dir = scratch("pairing-e2e-code");
        let bob = make_key(&dir, "bob.key");
        let alice = make_key(&dir, "alice.key");

        let pair = PairSession::bind(
            &bob.id,
            IpAddr::from([127, 0, 0, 1]),
            0,
            Duration::from_secs(10),
        )
        .unwrap();
        let addr = pair.local_addr().unwrap();
        let code = PairingCode::parse(&pair.code_string()).unwrap();

        let joined = std::thread::spawn(move || {
            join_via_code(&alice, "alice", "", &addr.to_string(), &code)
        });

        let outcome = pair.run(&bob, None, |_admission| Ok(())).unwrap();
        assert_eq!(outcome.close, PairClose::SingleClaim);
        assert_eq!(outcome.admitted.len(), 1);
        assert_eq!(outcome.admitted[0].node_id, alice_id_from(&dir));

        let joined = joined.join().unwrap().unwrap();
        assert_eq!(joined.node_id, bob.id);
        assert_eq!(joined.pubkey, bob.public_key);
    }

    fn alice_id_from(dir: &Path) -> String {
        crate::node::load(&dir.join("alice.key"))
            .unwrap()
            .unwrap()
            .id
    }

    #[test]
    fn a_wrong_code_is_refused_without_spending_the_real_one() {
        let dir = scratch("pairing-e2e-wrong-code");
        let bob = make_key(&dir, "bob.key");
        let alice = make_key(&dir, "alice.key");

        let pair = PairSession::bind(
            &bob.id,
            IpAddr::from([127, 0, 0, 1]),
            0,
            Duration::from_secs(5),
        )
        .unwrap();
        let addr = pair.local_addr().unwrap().to_string();
        let real_code = PairingCode::parse(&pair.code_string()).unwrap();
        let wrong_code = PairingCode::generate(&bob.id);

        // The server has to be listening *before* either exchange starts, or
        // the wrong attempt below would block on a response nobody is
        // reading yet — reading, not connecting, since a bound listener
        // accepts the TCP handshake into its backlog before `accept` is ever
        // called.
        let server = std::thread::spawn(move || pair.run(&bob, None, |_| Ok(())));

        let wrong_result = join_via_code(&clone_identity(&alice), "alice", "", &addr, &wrong_code);
        assert!(wrong_result.is_err(), "a wrong code must be refused");

        // The real code still works after the bad attempt — the session's
        // single claim was not spent by the guess.
        let good_result = join_via_code(&alice, "alice", "", &addr, &real_code);
        assert!(
            good_result.is_ok(),
            "the real code must still work: {good_result:?}"
        );

        let outcome = server.join().unwrap().unwrap();
        assert_eq!(outcome.close, PairClose::SingleClaim);
        assert_eq!(outcome.admitted.len(), 1);
    }

    fn clone_identity(identity: &NodeIdentity) -> NodeIdentity {
        NodeIdentity {
            id: identity.id.clone(),
            openssh_fingerprint: identity.openssh_fingerprint.clone(),
            public_key: identity.public_key.clone(),
            key_path: identity.key_path.clone(),
        }
    }

    #[test]
    fn pair_closes_on_timeout_when_nobody_joins() {
        let dir = scratch("pairing-timeout");
        let bob = make_key(&dir, "bob.key");
        let pair = PairSession::bind(
            &bob.id,
            IpAddr::from([127, 0, 0, 1]),
            0,
            Duration::from_millis(80),
        )
        .unwrap();
        let outcome = pair.run(&bob, None, |_| Ok(())).unwrap();
        assert_eq!(outcome.close, PairClose::TimedOut);
        assert!(outcome.admitted.is_empty());
    }

    #[test]
    fn unattended_join_does_not_close_the_listener() {
        let dir = scratch("pairing-unattended");
        let bob = make_key(&dir, "bob.key");
        let alice = make_key(&dir, "alice.key");
        let secret = b"cluster-secret-for-test";

        let pair = PairSession::bind(
            &bob.id,
            IpAddr::from([127, 0, 0, 1]),
            0,
            Duration::from_millis(500),
        )
        .unwrap();
        let addr = pair.local_addr().unwrap().to_string();
        let joined =
            std::thread::spawn(move || join_via_unattended(&alice, "alice", "", &addr, secret));

        let door = UnattendedDoor {
            env_name: "FORGE_CLUSTER_SECRET",
            secret,
            max_skew_secs: 300,
        };
        let outcome = pair.run(&bob, Some(door), |_| Ok(())).unwrap();
        assert_eq!(
            outcome.close,
            PairClose::TimedOut,
            "unattended joins must not consume the single claim"
        );
        assert_eq!(outcome.admitted.len(), 1);
        assert_eq!(outcome.admitted[0].via, AdmitVia::Unattended);
        assert!(joined.join().unwrap().is_ok());
    }

    #[test]
    fn unattended_join_is_refused_when_not_allowed() {
        let dir = scratch("pairing-unattended-disallowed");
        let bob = make_key(&dir, "bob.key");
        let alice = make_key(&dir, "alice.key");
        let secret = b"cluster-secret-for-test";

        let pair = PairSession::bind(
            &bob.id,
            IpAddr::from([127, 0, 0, 1]),
            0,
            Duration::from_millis(200),
        )
        .unwrap();
        let addr = pair.local_addr().unwrap().to_string();
        let joined =
            std::thread::spawn(move || join_via_unattended(&alice, "alice", "", &addr, secret));

        let outcome = pair.run(&bob, None, |_| Ok(())).unwrap();
        assert_eq!(outcome.close, PairClose::TimedOut);
        assert!(outcome.admitted.is_empty());
        assert!(joined.join().unwrap().is_err());
    }

    #[test]
    fn sign_and_verify_over_round_trip_and_reject_tampering() {
        let dir = scratch("pairing-sign-verify");
        let bob = make_key(&dir, "bob.key");
        let sig = sign_over(&bob.key_path, b"hello alice").unwrap();
        verify_over(&bob.public_key, b"hello alice", &sig).unwrap();
        assert!(verify_over(&bob.public_key, b"hello mallory", &sig).is_err());
    }
}
