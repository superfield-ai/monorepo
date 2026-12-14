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
//! Under `accounts: separate` each workload account runs a fastenv server of
//! its own (melt `docs/design/deploy.md`, "Separate accounts on the fastenv
//! provider"). The operator then gives one `--fastenv FILE` per account whose
//! workloads use `ccsd-proxy`, and each FILE adds `"account_uid": <uid>`, the
//! kernel UID of the account whose binds that server answers. [`Watches`]
//! routes each bind by the peer's kernel UID to the server of its account
//! only ([`ByAccount`]): a peer no enrollment names is refused
//! `NoAccountServer`, and an incarnation its own server does not know is
//! refused `NotInAccount`, each naming the peer UID. Several files must each
//! name a distinct `account_uid` and a distinct socket. One file without
//! `account_uid` keeps the one-server model: it serves every peer.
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
//! The token after start (feature `ccsd-refreshes-fastenv-token-end-to-end`,
//! `crate::fastenv_token`). fastenv binds a token to the one process it was
//! issued to and ends it within 60 minutes, so the operator issues ccsd's
//! token to ccsd's pid after ccsd starts (`fastenv issue-watcher-token --pid`)
//! and again before it ends. ccsd rereads `token_file` every
//! [`RENEW_PERIOD`] and adopts a changed token only when its claims grant the
//! three ops and nothing else and fastenv admits it from this process. At
//! start the file must exist and be private as above. A token whose claims
//! grant more is refused by name. One whose claims cannot be read (a
//! placeholder written before ccsd's pid was known) is not used: the watcher
//! starts with no token, reads nothing and binds nothing until a token is
//! adopted. Whether fastenv admits the start token is not checked at start:
//! a refused one shows as `SourceUnavailable` at the first bind. Recorded in
//! `ccsd/docs/architecture.md`.

use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Deserialize;

use crate::binding::{
    ActivationReceipt, BindFault, BindingIntent, ByAccount, Enrollment, LifecycleSource,
    ReceiptSigner, UseFault, Watcher,
};
use crate::fastenv_source::{FastenvSource, PresentFault};
use crate::fastenv_token::{read_claims, ClaimsFault, TokenFile};
use crate::runtime::{Clock, EnvRelease, Runtime};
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
    /// The workload account whose binds this server answers, under
    /// `accounts: separate`. Absent: the one server answers every peer.
    #[serde(default)]
    account_uid: Option<u32>,
}

/// Where the watcher's token events go: one line each.
pub type TokenLog = Arc<dyn Fn(&str) + Send + Sync>;

/// A checked enrollment: the watcher, built and not yet renewing.
pub struct Enrolled {
    watcher: Watcher<FastenvSource>,
    clock: Clock,
    token_file: TokenFile,
    log: TokenLog,
    /// The enrollment file, for errors that name it.
    file: PathBuf,
    socket: PathBuf,
    account_uid: Option<u32>,
}

/// This process's effective UID.
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Reads a file only this process's UID may read, refusing a missing or
/// foreign one by `name`.
pub(crate) fn private_file(
    name: &str,
    path: &Path,
    max: u64,
) -> Result<zeroize::Zeroizing<String>, String> {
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

/// The one token line of a token file's text, if it holds one.
pub(crate) fn token_line(text: &str) -> Option<&str> {
    let t = text.strip_suffix('\n').unwrap_or(text);
    (!t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic())).then_some(t)
}

/// Milliseconds since the epoch on the wall clock.
fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
    let token_text = private_file("token_file", &f.token_file, MAX_TOKEN_BYTES).map_err(bad)?;
    let token_meta = std::fs::symlink_metadata(&f.token_file).ok();
    let token = token_line(&token_text).ok_or_else(|| {
        bad(format!(
            "token_file {} does not hold one token line",
            f.token_file.display()
        ))
    })?;
    // A token whose claims grant more than the three ops is refused by name.
    // One whose claims cannot be read is not used (module header).
    let start_token = match read_claims(token) {
        Ok(c) => Some((token.to_owned(), c.exp_ms)),
        Err(e @ ClaimsFault::Wider(_)) => {
            return Err(bad(format!(
                "token_file {} is refused: {e}",
                f.token_file.display()
            )))
        }
        Err(ClaimsFault::Unreadable) => None,
    };
    let key = private_file("receipt_key_file", &f.receipt_key_file, MAX_KEY_BYTES).map_err(bad)?;
    let signer = ReceiptSigner::from_key_text(&key).ok_or_else(|| {
        bad(format!(
            "receipt_key_file {} does not hold a P-256 receipt key (64 hex digits)",
            f.receipt_key_file.display()
        ))
    })?;

    let source = match &start_token {
        Some((t, _)) => FastenvSource::new(f.socket.clone(), t.clone(), Arc::clone(&clock)),
        None => FastenvSource::without_token(f.socket.clone(), Arc::clone(&clock)),
    };
    let pinned_peer = format!("fastenv uid={} at {}", f.peer_uid, shown);
    if source.peer() != pinned_peer {
        return Err(bad(format!(
            "socket {shown} changed its peer while it was checked"
        )));
    }
    let token_file = TokenFile::new(
        f.token_file.clone(),
        MAX_TOKEN_BYTES,
        pinned_peer.clone(),
        token_meta.as_ref(),
        Some(token),
        start_token.as_ref().map(|(_, exp)| *exp),
    );
    if f.account_uid == Some(0) {
        return Err(bad(
            "account_uid is root (0). A workload account is an account of its own, never root"
                .into(),
        ));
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
        token_file,
        log: Arc::new(|_: &str| {}),
        file: file.to_path_buf(),
        socket: f.socket,
        account_uid: f.account_uid,
    })
}

/// Checks a set of enrollments as one watcher, before anything starts. One
/// file without `account_uid` is the one-server model. Otherwise every file
/// names an `account_uid`, and no two share it or their socket.
pub fn check_set(enrolled: &[Enrolled]) -> Result<(), String> {
    if enrolled.len() < 2 {
        return Ok(());
    }
    for (i, e) in enrolled.iter().enumerate() {
        let shown = e.file.display().to_string();
        let Some(uid) = e.account_uid else {
            return Err(format!(
                "--fastenv {shown:?}: account_uid is required when --fastenv is given more than once: \
                 each file enrolls the fastenv server of one workload account (accounts: separate)"
            ));
        };
        for o in &enrolled[..i] {
            let other = o.file.display().to_string();
            if o.account_uid == Some(uid) {
                return Err(format!(
                    "--fastenv {shown:?}: account_uid {uid} is also the account_uid of --fastenv {other:?}. \
                     Each workload account runs one fastenv server"
                ));
            }
            if o.socket == e.socket {
                return Err(format!(
                    "--fastenv {shown:?}: socket {} is also the socket of --fastenv {other:?}. \
                     Each workload account runs a fastenv server of its own",
                    e.socket.display()
                ));
            }
        }
    }
    Ok(())
}

/// Starts every enrollment of a set [`check_set`] passed: one renewal thread
/// and one token thread per server. One file without `account_uid` is
/// [`Watches::One`]; otherwise [`Watches::Accounts`], keyed by `account_uid`.
pub fn start_all(
    enrolled: Vec<Enrolled>,
    rt: Arc<Runtime>,
    period: Duration,
) -> std::io::Result<Watches> {
    check_set(&enrolled).map_err(std::io::Error::other)?;
    let one = enrolled.len() == 1 && enrolled[0].account_uid.is_none();
    let mut by_account = std::collections::BTreeMap::new();
    for e in enrolled {
        let uid = e.account_uid;
        let w = e.start(Arc::clone(&rt), period)?;
        if one {
            return Ok(Watches::One(w));
        }
        by_account.insert(uid.expect("check_set: every file names account_uid"), w);
    }
    Ok(Watches::Accounts(ByAccount::new(by_account)))
}

/// The daemon's watcher: one fastenv server for every peer, or one per
/// workload account, routed by the peer's kernel UID (module header).
pub enum Watches {
    One(FastenvWatch),
    Accounts(ByAccount<FastenvWatch>),
}

impl Watches {
    fn route<R>(
        &self,
        intent: &BindingIntent,
        bind: impl FnOnce(&FastenvWatch) -> Result<R, BindFault>,
    ) -> Result<R, BindFault> {
        match self {
            Self::One(w) => bind(w),
            Self::Accounts(by) => by.bind(intent.uid, bind),
        }
    }

    /// [`FastenvWatch::bind`] through the server of the peer's account.
    pub fn bind(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
    ) -> Result<ActivationReceipt, BindFault> {
        self.route(intent, |w| w.bind(rt, intent))
    }

    /// [`FastenvWatch::bind_with_env`] through the server of the peer's
    /// account, which is also the server the release is presented to.
    pub fn bind_with_env(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        env: &[(String, String)],
    ) -> Result<ActivationReceipt, BindFault> {
        self.route(intent, |w| w.bind_with_env(rt, intent, env))
    }

    /// [`FastenvWatch::bind_with_verifier`] through the server of the peer's
    /// account, which is also the server the verifier is presented to.
    pub fn bind_with_verifier(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        variable: &str,
        path: &str,
    ) -> Result<ActivationReceipt, BindFault> {
        self.route(intent, |w| w.bind_with_verifier(rt, intent, variable, path))
    }

    /// How many fastenv servers the watcher is enrolled with.
    pub fn servers(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Accounts(by) => by.iter().count(),
        }
    }

    /// [`FastenvWatch::stop_renewal`] on every server.
    pub fn stop_renewal(&self) {
        match self {
            Self::One(w) => w.stop_renewal(),
            Self::Accounts(by) => by.iter().for_each(|(_, w)| w.stop_renewal()),
        }
    }
}

impl Enrolled {
    /// The workload account this server answers for, if the file names one.
    pub fn account_uid(&self) -> Option<u32> {
        self.account_uid
    }

    /// The watcher the enrollment built.
    pub fn watcher(&self) -> &Watcher<FastenvSource> {
        &self.watcher
    }

    /// Whether enrollment gave the watcher a token. A start token whose
    /// claims cannot be read is not used.
    pub fn has_token(&self) -> bool {
        self.watcher.source().has_token()
    }

    /// Sends each token event (adopted, refused, ended) to `log` as one line.
    /// The daemon logs to stderr. The default drops them.
    pub fn with_log(mut self, log: TokenLog) -> Self {
        self.log = log;
        self
    }

    /// Starts renewing: a [`RenewerThread`] over the watcher, ticking every
    /// `period` (the daemon uses [`RENEW_PERIOD`]), and a [`TokenThread`]
    /// that rereads `token_file` every `period`.
    pub fn start(self, rt: Arc<Runtime>, period: Duration) -> std::io::Result<FastenvWatch> {
        let watcher = Arc::new(self.watcher);
        let renewer = Arc::new(Renewer::new(Arc::clone(&watcher), rt, self.clock));
        let thread = RenewerThread::spawn(Arc::clone(&renewer), period)?;
        let tokens = TokenThread::spawn(Arc::clone(&watcher), self.token_file, self.log, period)?;
        Ok(FastenvWatch {
            watcher,
            renewer: Mutex::new(Some(renewer)),
            thread: Mutex::new(Some(thread)),
            tokens: Mutex::new(Some(tokens)),
        })
    }
}

/// Rereads `token_file` every period on its own thread, so a slow fastenv
/// never delays a renewal tick.
pub struct TokenThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TokenThread {
    fn spawn(
        watcher: Arc<Watcher<FastenvSource>>,
        mut file: TokenFile,
        log: TokenLog,
        period: Duration,
    ) -> std::io::Result<Self> {
        let period = period.max(Duration::from_millis(10));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("ccsd-fastenv-token".into())
            .spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    file.tick(watcher.source(), wall_ms(), &*log);
                    std::thread::park_timeout(period);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

/// The running watcher: binds sessions for the daemon and renews them.
pub struct FastenvWatch {
    watcher: Arc<Watcher<FastenvSource>>,
    renewer: Mutex<Option<Arc<Renewer<FastenvSource>>>>,
    thread: Mutex<Option<RenewerThread>>,
    tokens: Mutex<Option<TokenThread>>,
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

    /// `WatcherSessionBindEnv` (wire type 72): binds as [`Self::bind`],
    /// releases each `(variable, static secret path)` in `env` under typed
    /// policy ([`Watcher::bind_with_env`]), then presents the receipt and the
    /// release to the enrolled fastenv itself as one type 71 frame. The
    /// values go only to fastenv, never back to the caller. Any refusal
    /// presents nothing.
    pub fn bind_with_env(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        env: &[(String, String)],
    ) -> Result<ActivationReceipt, BindFault> {
        let (receipt, release) = self.watcher.bind_with_env(rt, intent, env)?;
        self.present(receipt, &release)
    }

    /// `WatcherSessionBindScramVerifier` (wire type 75, ADR 0013 step 10):
    /// binds as [`Self::bind`], releases a SCRAM-SHA-256 verifier of the
    /// Postgres provider's entry `path` under typed policy
    /// ([`Watcher::bind_with_verifier`]), then presents the receipt and the
    /// verifier, as the variable `variable`, to the enrolled fastenv itself
    /// as one type 71 frame. fastenv holds it in memory until that
    /// incarnation's barrier release. The verifier never goes back to the
    /// caller. Any refusal presents nothing.
    pub fn bind_with_verifier(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        variable: &str,
        path: &str,
    ) -> Result<ActivationReceipt, BindFault> {
        let (receipt, release) = self
            .watcher
            .bind_with_verifier(rt, intent, variable, path)?;
        self.present(receipt, &release)
    }

    /// Presents `receipt` and `release` to fastenv as one type 71 frame.
    fn present(
        &self,
        receipt: ActivationReceipt,
        release: &EnvRelease,
    ) -> Result<ActivationReceipt, BindFault> {
        match self
            .watcher
            .source()
            .present_receipt_with_env(&receipt, release)
        {
            Ok(()) => Ok(receipt),
            Err(PresentFault::Unavailable) => Err(BindFault::SourceUnavailable),
            Err(PresentFault::Refused(why)) => Err(BindFault::PresentRefused(why)),
        }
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

    /// Whether the token thread rereads `token_file`.
    pub fn rereading_token(&self) -> bool {
        self.tokens.lock().unwrap().is_some()
    }

    /// Stops the renewal thread and the token thread for good, within one
    /// period, and drops the renewer's hold on the runtime. Every bound
    /// session then expires at its deadline. The daemon calls it at shutdown,
    /// before it closes the store.
    pub fn stop_renewal(&self) {
        if let Some(t) = self.thread.lock().unwrap().take() {
            t.stop();
        }
        if let Some(t) = self.tokens.lock().unwrap().take() {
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
// server, a supervised broker and a real Postgres), the refusals by name in
// `fastenv_watch_tests.rs`, and the token after start in
// `fastenv_token_tests.rs` and `tests/fastenv_token_refresh.rs` (the shipped
// binary against fastenv in its own process).
#[cfg(test)]
#[path = "fastenv_watch_tests.rs"]
mod fastenv_watch_tests;
