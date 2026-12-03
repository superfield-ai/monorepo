//! The daemon's fastenv watcher token after start: it rereads `token_file`
//! and adopts the operator's next token before the old one ends. Feature
//! `ccsd-refreshes-fastenv-token-end-to-end`, decided from canon, 6 November
//! 2026 (the owner delegates technical calls). Recorded in
//! `ccsd/docs/architecture.md`, "The daemon's fastenv watcher and renewal".
//!
//! fastenv issues a watcher token to one named process and nothing else
//! (`crates/fastenv/src/watcher_token.rs`, `fastenv issue-watcher-token --pid`),
//! for at most 60 minutes, and never renews one silently: the operator issues
//! again. So a token for ccsd's own pid exists only after ccsd starts, and
//! ends while ccsd runs. Each choice below is the most conservative one
//! chapter 9 and service-seam.md "The watcher token, as implemented" allow:
//!
//! * **ccsd rereads; it never asks.** The operator, never ccsd, issues the
//!   token and writes it to `token_file` (the command writes it in one
//!   rename). ccsd holds no issuing authority and never speaks on fastenv's
//!   operator socket.
//! * **Every reread is checked as at start.** A regular file of this UID with
//!   mode 0600 and one token line, or it is refused and the current token is
//!   kept.
//! * **The scope is read before the token is sent anywhere.** The token's
//!   claims are read ([`read_claims`]) and a token that grants anything but
//!   `attest`, `attest_snapshot` and `present_receipt`, or whose claims
//!   cannot be read, is refused unused. ccsd does not verify fastenv's MAC
//!   (it holds no key); fastenv does at every call.
//! * **A token is adopted only once fastenv admits it from this process.**
//!   After the peer pin is checked again, one `attest_snapshot` presents the
//!   new token ([`crate::fastenv_source::FastenvSource::probe`]). fastenv
//!   binds a token to the process it was issued to, so a token issued to
//!   another process is refused there, and ccsd keeps its current one.
//! * **Each token is judged once.** The file's identity (inode, size and
//!   times) only says when to read it again. A rename over `token_file`
//!   updates the replaced file's ctime a moment before the path shows the new
//!   file, so a reread can see the old file with a new identity. ccsd keeps
//!   the SHA-256 digest of the last token it judged and treats the same token
//!   text as unchanged: it is never presented, adopted or logged twice.
//! * **A token fastenv did not answer for is not judged.** When the socket
//!   refuses the connection or no reply comes within
//!   [`crate::fastenv_source::CALL_TIMEOUT`], fastenv neither admitted nor
//!   refused the token. ccsd keeps its current one, logs that once, and
//!   presents the new token again on the next reread until fastenv answers.
//!   A token judged once on a busy host's timeout was lost for good, and
//!   renewal stopped when the current one ended
//!   (`ccsd-fastenv-token-refresh-still-fails-one-in-three`).
//! * **An expired token is never adopted,** and the moment the current one
//!   ends is logged once: the watcher then reads nothing, renews nothing, and
//!   every session lapses at its own deadline.

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::binding::LifecycleSource;
use crate::fastenv_source::{FastenvSource, ProbeFault};

/// The operations a watcher token may grant. fastenv's
/// `socket_grant::WATCHER_OPS`.
pub const WATCHER_OPS: [&str; 3] = ["attest", "attest_snapshot", "present_receipt"];

/// fastenv's token wire form: `fgt1.<generation>.<hex claims>.<hex mac>`.
const TOKEN_PREFIX: &str = "fgt1";

/// The grant fields fastenv's `socket_grant::Grant` has. Each but `ops` must
/// grant nothing. A field ccsd does not know is refused: its meaning is
/// unknown, so the token may grant more.
const EMPTY_SET_FIELDS: [&str; 8] = [
    "deployments",
    "services",
    "replica_families",
    "images",
    "endpoints",
    "mounts",
    "tiers",
    "profiles",
];

/// What ccsd reads from a token's claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClaims {
    /// When the token ends, in milliseconds since the epoch.
    pub exp_ms: u64,
    pub ops: BTreeSet<String>,
}

/// Why a token's claims were refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimsFault {
    /// The claims cannot be read as a fastenv token's.
    Unreadable,
    /// The claims grant more than a watcher token may, with what.
    Wider(String),
}

impl std::fmt::Display for ClaimsFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str("its claims cannot be read as a fastenv token"),
            Self::Wider(what) => write!(
                f,
                "it grants {what}: a watcher token grants attest, attest_snapshot and \
                 present_receipt only"
            ),
        }
    }
}

/// Reads the claims of a fastenv token and refuses one that grants more than
/// [`WATCHER_OPS`]: another op, any other grant field, delegation, or a
/// sandbox caller's incarnation. Unverified: only fastenv holds the key.
pub fn read_claims(token: &str) -> Result<TokenClaims, ClaimsFault> {
    let unreadable = || ClaimsFault::Unreadable;
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 4 || parts[0] != TOKEN_PREFIX {
        return Err(unreadable());
    }
    let body = hex::decode(parts[2]).map_err(|_| unreadable())?;
    let claims: Value = serde_json::from_slice(&body).map_err(|_| unreadable())?;
    let exp_ms = claims["exp_ms"].as_u64().ok_or_else(unreadable)?;
    if claims["aud_service"] != "fastenv" {
        return Err(unreadable());
    }
    match claims["incarnation"].as_str() {
        Some("") => {}
        Some(_) => return Err(ClaimsFault::Wider("a sandbox caller's identity".into())),
        None => return Err(unreadable()),
    }
    let grant = claims["grant"].as_object().ok_or_else(unreadable)?;
    let wider = |what: &str| ClaimsFault::Wider(what.to_owned());
    let mut ops = BTreeSet::new();
    for (k, v) in grant {
        match k.as_str() {
            "ops" => {
                for op in v.as_array().ok_or_else(unreadable)? {
                    let op = op.as_str().ok_or_else(unreadable)?;
                    if !WATCHER_OPS.contains(&op) {
                        return Err(wider(&format!("the op {op:?}")));
                    }
                    ops.insert(op.to_owned());
                }
            }
            f if EMPTY_SET_FIELDS.contains(&f) => {
                if !v.as_array().ok_or_else(unreadable)?.is_empty() {
                    return Err(wider(f));
                }
            }
            "ceilings" => {
                if !v.as_object().ok_or_else(unreadable)?.is_empty() {
                    return Err(wider("ceilings"));
                }
            }
            "mutation_budget" => {
                if !(v.is_null() || v.is_u64()) {
                    return Err(unreadable());
                }
            }
            "delegate" => match v.as_bool() {
                Some(false) => {}
                Some(true) => return Err(wider("delegation")),
                None => return Err(unreadable()),
            },
            other => return Err(wider(&format!("the unknown field {other:?}"))),
        }
    }
    if ops.is_empty() {
        return Err(unreadable());
    }
    Ok(TokenClaims { exp_ms, ops })
}

/// The identity of the file at `token_file` when it was last read. A rename
/// over it, as `fastenv issue-watcher-token` does, changes the inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileId {
    fn of(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

/// What one reread did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reread {
    /// The file is as it was last read.
    Unchanged,
    /// fastenv admitted the new token, and the source now presents it.
    Adopted { exp_ms: u64 },
    /// The new token was refused, with why. The current token is kept.
    Refused(String),
    /// fastenv did not answer, so the new token was not judged. The current
    /// token is kept, and the new one is presented again on the next reread.
    Unanswered,
}

/// `token_file`, reread after start. One per enrolled watcher.
pub struct TokenFile {
    path: PathBuf,
    max_bytes: u64,
    /// The peer the enrollment pinned: a token is never shown to another.
    pinned_peer: String,
    seen: Option<FileId>,
    /// The SHA-256 digest of the last token text judged, adopted or refused.
    /// The same token is never judged again, whatever the file's identity.
    judged: Option<[u8; 32]>,
    /// The digest of the token fastenv last left unanswered, and whether that
    /// is new since the last reread: one line per token, however many rereads
    /// fastenv leaves unanswered.
    unanswered: Option<[u8; 32]>,
    unanswered_new: bool,
    /// When the token the source presents ends, if ccsd could read it.
    current_exp_ms: Option<u64>,
    expiry_logged: bool,
}

impl TokenFile {
    /// `token_file` as enrollment read it: `seen` is the file it read,
    /// `judged` the token line enrollment judged, and `current_exp_ms` the end
    /// of the token it gave the source, if any.
    pub(crate) fn new(
        path: PathBuf,
        max_bytes: u64,
        pinned_peer: String,
        seen: Option<&std::fs::Metadata>,
        judged: Option<&str>,
        current_exp_ms: Option<u64>,
    ) -> Self {
        Self {
            path,
            max_bytes,
            pinned_peer,
            seen: seen.map(FileId::of),
            judged: judged.map(digest),
            unanswered: None,
            unanswered_new: false,
            current_exp_ms,
            expiry_logged: false,
        }
    }

    /// When the token the source presents ends, if known.
    pub fn current_exp_ms(&self) -> Option<u64> {
        self.current_exp_ms
    }

    /// Rereads `token_file` if it changed since it was last read, and adopts
    /// the new token on `source` only when every check passes and fastenv
    /// admits it. `now_ms` is the wall clock; `log` takes one line per event.
    pub fn tick(&mut self, source: &FastenvSource, now_ms: u64, log: &dyn Fn(&str)) -> Reread {
        let r = self.reread(source, now_ms);
        let shown = self.path.display();
        match &r {
            Reread::Unchanged => {}
            Reread::Unanswered => {
                if self.unanswered_new {
                    log(&format!(
                        "--fastenv: fastenv did not answer for the new watcher token in \
                         token_file {shown}; the current token is kept and the new one is \
                         presented again"
                    ));
                }
            }
            Reread::Adopted { exp_ms } => {
                self.current_exp_ms = Some(*exp_ms);
                self.expiry_logged = false;
                log(&format!(
                    "--fastenv: adopted the new watcher token in token_file {shown}; it ends in {} s",
                    exp_ms.saturating_sub(now_ms) / 1000
                ));
            }
            Reread::Refused(why) => log(&format!(
                "--fastenv: refused the new watcher token in token_file {shown}: {why}; \
                 the current token is kept"
            )),
        }
        if let Some(exp) = self.current_exp_ms {
            if now_ms >= exp && !self.expiry_logged {
                self.expiry_logged = true;
                log(&format!(
                    "--fastenv: the watcher token ended; the watcher reads and renews nothing \
                     until the operator writes a new one to token_file {shown}"
                ));
            }
        }
        r
    }

    fn reread(&mut self, source: &FastenvSource, now_ms: u64) -> Reread {
        let m = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            // A missing file is the operator replacing it: keep the current
            // token and look again next tick.
            Err(_) => return Reread::Unchanged,
        };
        let id = FileId::of(&m);
        if self.seen == Some(id) {
            return Reread::Unchanged;
        }
        // Each version of the file is read once, unless fastenv left its
        // token unanswered.
        self.seen = Some(id);
        let text =
            match crate::fastenv_watch::private_file("token_file", &self.path, self.max_bytes) {
                Ok(t) => t,
                Err(e) => return Reread::Refused(e),
            };
        let token = match crate::fastenv_watch::token_line(&text) {
            Some(t) => t,
            None => return Reread::Refused("it does not hold one token line".into()),
        };
        // The same token under a new file identity is not a new token.
        let d = digest(token);
        if self.judged == Some(d) {
            return Reread::Unchanged;
        }
        let r = self.judge(token, source, now_ms);
        if r == Reread::Unanswered {
            // Not judged: read the file again next tick, whatever its identity.
            self.seen = None;
            self.unanswered_new = self.unanswered != Some(d);
            self.unanswered = Some(d);
        } else {
            self.judged = Some(d);
            self.unanswered = None;
        }
        r
    }

    /// Judges one new token: its claims, its end, the peer pin, then fastenv.
    fn judge(&self, token: &str, source: &FastenvSource, now_ms: u64) -> Reread {
        let claims = match read_claims(token) {
            Ok(c) => c,
            Err(e) => return Reread::Refused(e.to_string()),
        };
        if claims.exp_ms <= now_ms {
            return Reread::Refused("it has already ended".into());
        }
        match source.peer() {
            // No peer could be read: the socket did not take the connection.
            p if p.is_empty() => return Reread::Unanswered,
            p if p != self.pinned_peer => {
                return Reread::Refused(format!(
                    "the socket is no longer served by the pinned {}",
                    self.pinned_peer
                ))
            }
            _ => {}
        }
        match source.probe(token) {
            Ok(()) => {
                source.set_token(token.to_owned());
                Reread::Adopted {
                    exp_ms: claims.exp_ms,
                }
            }
            Err(ProbeFault::Unavailable) => Reread::Unanswered,
            Err(ProbeFault::Refused(why)) => Reread::Refused(format!(
                "fastenv refused it ({why}): it was issued to another process, or revoked"
            )),
        }
    }
}

/// The digest a token is remembered by: never the token itself.
fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

// Tests: `fastenv_token_tests.rs` (the scope check by name, and the reread
// against a real in-process fastenv server) and `tests/fastenv_token_refresh.rs`
// (the shipped `ccsd` against fastenv in its own process).
#[cfg(test)]
#[path = "fastenv_token_tests.rs"]
mod fastenv_token_tests;
