//! The daemon's enrolled fastenv lifecycle watcher and its renewal thread
//! (runtime chapter 7 steps 5 and 6, "Liveness, expiry, and denial").
//! Feature `ccsd-daemon-renews-from-fastenv`, decided from canon, 6 November
//! 2026.
//!
//! The operator enrolls fastenv with one `ccsd --fastenv FILE`. FILE is a JSON
//! document:
//!
//! ```json
//! {
//!   "socket": "/run/fastenv/fastenv.sock",
//!   "peer_uid": 990,
//!   "token_file": "/etc/ccsd/fastenv.token",
//!   "receipt_key_file": "/etc/ccsd/receipt.key",
//!   "domain": "dom",
//!   "audience": "fastenv-dom",
//!   "issuer_id": "<32 hex digits>",
//!   "key_epoch": 3
//! }
//! ```
//!
//! [`enroll`] checks every piece before the store opens and refuses a missing
//! or foreign one by name:
//!
//! * `socket` must exist, be a socket, and be served by `peer_uid`, the kernel
//!   UID fastenv runs as (`SO_PEERCRED`). A socket served by any other UID is
//!   foreign. The watcher pins `fastenv uid=<peer_uid> at <socket>` and
//!   checks it again before every bind and every reconciliation.
//! * `token_file` holds fastenv's socket grant token for the watcher, the one
//!   that grants `attest`, `attest_snapshot` and `present_receipt`. It is never
//!   on the command line.
//! * `receipt_key_file` holds the receipt issuer key, CCSD's own receipt
//!   signing key: the P-256 private scalar as 64 hex digits
//!   ([`ReceiptSigner::from_key_text`]; `ccsd-ctl receipt-key create FILE`
//!   writes one and prints the public key the operator enrolls in fastenv).
//! * Both files must be regular files owned by this process's UID with no
//!   group or other access. A file owned by another UID, or readable by
//!   others, is foreign: anyone else who can read it can mint receipts or
//!   speak as the watcher.
//! * `domain`, `audience`, `issuer_id` and `key_epoch` are what the operator
//!   enrolled in fastenv's domain policy, and every receipt names them.
//!
//! [`Enrolled::start`] then runs a [`RenewerThread`] over the watcher, which
//! ticks every [`RENEW_PERIOD`]: it reconciles from fastenv's
//! `attest_snapshot`, journals expiries and renews every session the watcher
//! bound (`watcher.rs`). [`FastenvWatch::bind`] is what the daemon's
//! `WatcherSessionBind` (wire type 67) calls: [`Watcher::bind`], which reads
//! the prepared record from fastenv itself and never trusts the caller.
//!
//! Not checked at start: whether fastenv accepts the token. fastenv binds a
//! token to the process it was issued for (`crates/fastenv/src/socket_grant.rs`),
//! and fastenv has no operator command that issues one to a host service yet,
//! so a refused token shows as `SourceUnavailable` at the first bind and as a
//! stale watcher that renews nothing. Recorded in `ccsd/docs/architecture.md`.

use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use crate::binding::{
    ActivationReceipt, BindFault, BindingIntent, Enrollment, LifecycleSource, ReceiptSigner,
    UseFault, Watcher,
};
use crate::fastenv_source::FastenvSource;
use crate::runtime::{Clock, Runtime};
use crate::watcher::{Renewer, RenewerThread};

/// How often the daemon's renewer ticks. Well inside the 5-second
/// reconciliation interval, so a renewal due at 20 seconds is never late by
/// more than a second.
pub const RENEW_PERIOD: Duration = Duration::from_secs(1);
/// Lifetime of every receipt the daemon issues: half the 30-second cap, as
/// the watcher's own tests use.
pub const RECEIPT_TTL_SECS: u64 = 15;
/// Longest token file read. fastenv refuses a longer token unread.
const MAX_TOKEN_BYTES: u64 = 16 * 1024;
/// Longest receipt key file read.
const MAX_KEY_BYTES: u64 = 4096;
/// Longest domain or audience.
const MAX_NAME_LEN: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentFile {
    socket: PathBuf,
    peer_uid: u32,
    token_file: PathBuf,
    receipt_key_file: PathBuf,
    domain: String,
    audience: String,
    issuer_id: String,
    key_epoch: u64,
}

/// A checked enrollment: the watcher, built and not yet renewing.
pub struct Enrolled {
    watcher: Watcher<FastenvSource>,
    clock: Clock,
}

/// This process's effective UID.
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Reads a file only this process's UID may read, refusing a missing or
/// foreign one by `name`.
fn private_file(name: &str, path: &Path, max: u64) -> Result<zeroize::Zeroizing<String>, String> {
    let shown = path.display();
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{name} {shown} is missing"))
        }
        Err(e) => return Err(format!("{name} {shown} cannot be read: {e}")),
    };
    if !m.file_type().is_file() {
        return Err(format!(
            "{name} {shown} is not a regular file (a symlink is refused)"
        ));
    }
    let me = euid();
    if m.uid() != me {
        return Err(format!(
            "{name} {shown} is foreign: owned by UID {}, not this process's UID {me}",
            m.uid()
        ));
    }
    if m.mode() & 0o077 != 0 {
        return Err(format!(
            "{name} {shown} is foreign: mode {:o} gives group or other access; it must be 0600",
            m.mode() & 0o7777
        ));
    }
    if m.len() > max {
        return Err(format!("{name} {shown} is longer than {max} bytes"));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("{name} {shown} cannot be read: {e}"))?;
    Ok(zeroize::Zeroizing::new(text))
}

fn hex16(name: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{name} must be 32 hex digits");
    if v.len() != 32 {
        return Err(bad());
    }
    hex::decode(v)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(bad)
}

fn valid_name(v: &str) -> bool {
    !v.is_empty() && v.len() <= MAX_NAME_LEN && v.bytes().all(|b| b.is_ascii_graphic())
}

/// Checks the enrollment file `file` and builds the watcher it describes, on
/// `clock`, which must be the runtime's clock. Every error names the piece it
/// is about, after `--fastenv "FILE":`.
pub fn enroll(file: &Path, clock: Clock) -> Result<Enrolled, String> {
    let bad = |e: String| format!("--fastenv {:?}: {e}", file.display().to_string());
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let f: EnrollmentFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if !valid_name(&f.domain) {
        return Err(bad(format!(
            "domain {:?} is empty or not printable",
            f.domain
        )));
    }
    if !valid_name(&f.audience) {
        return Err(bad(format!(
            "audience {:?} is empty or not printable",
            f.audience
        )));
    }
    let issuer_id = hex16("issuer_id", &f.issuer_id).map_err(bad)?;

    // The socket: present, a socket, and served by the enrolled UID.
    if !f.socket.is_absolute() {
        return Err(bad("socket must be an absolute path".into()));
    }
    let shown = f.socket.display();
    match std::fs::symlink_metadata(&f.socket) {
        Ok(m) if m.file_type().is_socket() => {}
        Ok(_) => return Err(bad(format!("socket {shown} is not a socket"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(bad(format!(
                "socket {shown} is missing: fastenv is not serving it"
            )))
        }
        Err(e) => return Err(bad(format!("socket {shown} cannot be read: {e}"))),
    }
    let s = UnixStream::connect(&f.socket)
        .map_err(|e| bad(format!("socket {shown}: nothing serves it: {e}")))?;
    let served_by = ccsd_peercred::peer_credentials(&s)
        .map_err(|e| bad(format!("socket {shown}: its peer cannot be read: {e}")))?
        .uid;
    drop(s);
    if served_by != f.peer_uid {
        return Err(bad(format!(
            "socket {shown} is foreign: served by UID {served_by}, not the enrolled \
             fastenv UID {} (peer_uid)",
            f.peer_uid
        )));
    }

    // The token and the receipt issuer key: private files of this UID.
    let token = private_file("token_file", &f.token_file, MAX_TOKEN_BYTES).map_err(bad)?;
    let token = token.strip_suffix('\n').unwrap_or(&token);
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad(format!(
            "token_file {} does not hold one token line",
            f.token_file.display()
        )));
    }
    let key = private_file("receipt_key_file", &f.receipt_key_file, MAX_KEY_BYTES).map_err(bad)?;
    let signer = ReceiptSigner::from_key_text(&key).ok_or_else(|| {
        bad(format!(
            "receipt_key_file {} does not hold a P-256 receipt key (64 hex digits)",
            f.receipt_key_file.display()
        ))
    })?;

    let source = FastenvSource::new(f.socket.clone(), token.to_owned(), Arc::clone(&clock));
    let pinned_peer = format!("fastenv uid={} at {}", f.peer_uid, shown);
    if source.peer() != pinned_peer {
        return Err(bad(format!(
            "socket {shown} changed its peer while it was checked"
        )));
    }
    let enrollment = Enrollment {
        domain: f.domain,
        audience: f.audience,
        issuer_id,
        key_epoch: f.key_epoch,
        pinned_peer,
    };
    Ok(Enrolled {
        watcher: Watcher::new(
            source,
            enrollment,
            signer,
            Arc::clone(&clock),
            RECEIPT_TTL_SECS,
        ),
        clock,
    })
}

impl Enrolled {
    /// The watcher the enrollment built.
    pub fn watcher(&self) -> &Watcher<FastenvSource> {
        &self.watcher
    }

    /// Starts renewing: a [`RenewerThread`] over the watcher, ticking every
    /// `period` (the daemon uses [`RENEW_PERIOD`]).
    pub fn start(self, rt: Arc<Runtime>, period: Duration) -> std::io::Result<FastenvWatch> {
        let watcher = Arc::new(self.watcher);
        let renewer = Arc::new(Renewer::new(Arc::clone(&watcher), rt, self.clock));
        let thread = RenewerThread::spawn(Arc::clone(&renewer), period)?;
        Ok(FastenvWatch {
            watcher,
            renewer: Mutex::new(Some(renewer)),
            thread: Mutex::new(Some(thread)),
        })
    }
}

/// The running watcher: binds sessions for the daemon and renews them.
pub struct FastenvWatch {
    watcher: Arc<Watcher<FastenvSource>>,
    renewer: Mutex<Option<Arc<Renewer<FastenvSource>>>>,
    thread: Mutex<Option<RenewerThread>>,
}

impl FastenvWatch {
    /// Binds the session `intent` names through [`Watcher::bind`]: the
    /// watcher reads the prepared record from fastenv itself. The intent is
    /// never evidence.
    pub fn bind(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
    ) -> Result<ActivationReceipt, BindFault> {
        self.watcher.bind(rt, intent)
    }

    pub fn watcher(&self) -> &Arc<Watcher<FastenvSource>> {
        &self.watcher
    }

    /// Why the renewer let a session lapse, if it did.
    pub fn lapsed(&self, id: &[u8; 16]) -> Option<UseFault> {
        self.renewer.lock().unwrap().as_ref()?.lapsed(id)
    }

    /// Whether the renewal thread runs.
    pub fn renewing(&self) -> bool {
        self.thread.lock().unwrap().is_some()
    }

    /// Stops the renewal thread for good, within one period, and drops the
    /// renewer's hold on the runtime. Every bound session then expires at its
    /// deadline. The daemon calls it at shutdown, before it closes the store.
    pub fn stop_renewal(&self) {
        if let Some(t) = self.thread.lock().unwrap().take() {
            t.stop();
        }
        self.renewer.lock().unwrap().take();
    }
}

impl Drop for FastenvWatch {
    fn drop(&mut self) {
        self.stop_renewal();
    }
}

// Tests: `tests/fastenv_renewal.rs` (the daemon, a real in-process fastenv
// server, a supervised broker and a real Postgres) and the refusals by name in
// `fastenv_watch_tests.rs`.
#[cfg(test)]
#[path = "fastenv_watch_tests.rs"]
mod fastenv_watch_tests;
