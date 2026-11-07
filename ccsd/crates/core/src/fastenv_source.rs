//! The fastenv wire client: the real [`LifecycleSource`] of CCSD's lifecycle
//! watcher (chapter 7 steps 5 and 6). Feature
//! `fastenv-serves-attest-and-receipt`, decided from canon, 6 November 2026.
//!
//! It speaks fastenv's version 1 wire: one JSON line per request, on a fresh
//! connection to fastenv's unix socket, carrying the watcher's socket grant
//! token. It sends three frames (`crates/fastenv/src/attest_wire.rs`):
//!
//! * `attest`: the prepared record and process identity of one incarnation.
//! * `attest_snapshot`: the state of every incarnation fastenv prepared under
//!   `ccsd-proxy`, with a sequence that never decreases.
//! * `present_receipt`: the activation receipt, as one `ccsd-protocol` frame
//!   payload of message type 66, hex encoded
//!   ([`ActivationReceipt::frame_payload`]).
//!
//! The token grants only those three ops: no launch, exec or secret authority.
//!
//! Peer pinning. [`FastenvSource::peer`] is the kernel's view of the process
//! that serves the socket (`SO_PEERCRED`): its UID, and the socket path, as
//! `fastenv uid=<uid> at <path>`. The watcher compares it with the enrolled
//! `pinned_peer` before every bind and every reconciliation, so a watcher
//! pinned to another peer refuses `NotEnrolled` and reads nothing as liveness.
//!
//! Observation time. fastenv reads the record and the states for each request
//! and answers at once. The source stamps `observed_at` with the watcher's own
//! clock when the reply arrives, so the watcher's freshness window measures one
//! clock, never two hosts' clocks. A request that takes longer than
//! [`CALL_TIMEOUT`] is `Unavailable`.
//!
//! Honest scope: proven against a real in-process fastenv server with a
//! fixture cgroup host (`fastenv_source_tests.rs`). Advisory, development
//! host. The `ccsd` daemon starts this client when `--fastenv FILE` enrolls
//! the socket, token and receipt key (`crate::fastenv_watch`, feature
//! `ccsd-daemon-renews-from-fastenv`).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use serde_json::{json, Value};

use crate::binding::{
    uuid_text, ActivationReceipt, IncarnationState, LifecycleSource, PreparedRecord, Snapshot,
    SourceError,
};
use crate::runtime::Clock;

/// Longest one request may take, connect to reply.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest reply line read.
const MAX_REPLY: u64 = 1 << 20;

/// Why a probe of a new token did not admit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFault {
    /// fastenv did not answer: the socket refused the connection, or no reply
    /// came within [`CALL_TIMEOUT`]. Nothing was judged.
    Unavailable,
    /// fastenv answered and refused the token, with its reason.
    Refused(String),
}

/// Why fastenv did not take a presented receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentFault {
    Unavailable,
    /// fastenv refused it, with its reason (for example `no-prepared-record`).
    Refused(String),
}

/// A read-only connection to one fastenv version 1 server.
///
/// The token can be replaced while the source is in use
/// ([`FastenvSource::set_token`]): fastenv's watcher token ends within 60
/// minutes, so the daemon adopts the operator's next one
/// (`crate::fastenv_watch`, feature `ccsd-refreshes-fastenv-token-end-to-end`).
/// With no token every call is `Unavailable` and nothing is sent.
pub struct FastenvSource {
    socket: PathBuf,
    token: RwLock<Option<zeroize::Zeroizing<String>>>,
    clock: Clock,
}

impl FastenvSource {
    pub fn new(socket: PathBuf, token: String, clock: Clock) -> Self {
        Self {
            socket,
            token: RwLock::new(Some(zeroize::Zeroizing::new(token))),
            clock,
        }
    }

    /// A source with no token yet: every call is `Unavailable` until
    /// [`Self::set_token`].
    pub fn without_token(socket: PathBuf, clock: Clock) -> Self {
        Self {
            socket,
            token: RwLock::new(None),
            clock,
        }
    }

    /// Replaces the token every later call presents.
    pub fn set_token(&self, token: String) {
        *self.token.write().unwrap_or_else(|e| e.into_inner()) =
            Some(zeroize::Zeroizing::new(token));
    }

    /// Whether the source holds a token.
    pub fn has_token(&self) -> bool {
        self.token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Asks fastenv whether it admits `token` from this process, with one
    /// `attest_snapshot`, without adopting it. fastenv binds a token to the
    /// process it was issued to, so a token issued to another process is
    /// [`ProbeFault::Refused`] here. A fastenv that did not answer within
    /// [`CALL_TIMEOUT`] judged nothing: [`ProbeFault::Unavailable`].
    pub fn probe(&self, token: &str) -> Result<(), ProbeFault> {
        match self.call_with(token, json!({"query": "attest_snapshot"})) {
            Err(_) => Err(ProbeFault::Unavailable),
            Ok(v) if v["ok"] == json!(true) => Ok(()),
            Ok(v) => Err(ProbeFault::Refused(
                v["error"]["refusal"]["reason"]
                    .as_str()
                    .or_else(|| v["error"]["message"].as_str())
                    .or_else(|| v["error"]["kind"].as_str())
                    .unwrap_or("refused")
                    .to_owned(),
            )),
        }
    }

    fn call(&self, line: Value) -> Result<Value, SourceError> {
        let token = self
            .token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(SourceError::Unavailable)?;
        self.call_with(&token, line)
    }

    fn call_with(&self, token: &str, mut line: Value) -> Result<Value, SourceError> {
        let s = UnixStream::connect(&self.socket).map_err(|_| SourceError::Unavailable)?;
        s.set_read_timeout(Some(CALL_TIMEOUT))
            .and_then(|()| s.set_write_timeout(Some(CALL_TIMEOUT)))
            .map_err(|_| SourceError::Unavailable)?;
        line["protocol"] = json!(1);
        line["token"] = Value::String(token.to_owned());
        let mut w = s.try_clone().map_err(|_| SourceError::Unavailable)?;
        writeln!(w, "{line}").map_err(|_| SourceError::Unavailable)?;
        let mut out = String::new();
        BufReader::new(s.take(MAX_REPLY))
            .read_line(&mut out)
            .map_err(|_| SourceError::Unavailable)?;
        serde_json::from_str(&out).map_err(|_| SourceError::Unavailable)
    }

    /// Hands fastenv the receipt for the next `activate` of its incarnation.
    /// fastenv verifies and consumes it at `activate`, before the barrier is
    /// released, never here.
    pub fn present_receipt(&self, receipt: &ActivationReceipt) -> Result<(), PresentFault> {
        self.present_receipt_for(&receipt.body.incarnation_id, receipt)
    }

    /// As [`Self::present_receipt`], for a named incarnation. fastenv refuses
    /// at `activate` a receipt that names another one (`wrong-incarnation`).
    pub fn present_receipt_for(
        &self,
        incarnation: &[u8; 16],
        receipt: &ActivationReceipt,
    ) -> Result<(), PresentFault> {
        let mut rid = [0u8; 16];
        getrandom::fill(&mut rid).map_err(|_| PresentFault::Unavailable)?;
        let v = self
            .call(json!({
                "query": "present_receipt",
                "incarnation": uuid_text(incarnation),
                "receipt": hex::encode(receipt.frame_payload(rid)),
            }))
            .map_err(|_| PresentFault::Unavailable)?;
        if v["ok"] == json!(true) {
            return Ok(());
        }
        Err(PresentFault::Refused(
            v["error"]["refusal"]["reason"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
                .unwrap_or("refused")
                .to_owned(),
        ))
    }
}

impl FastenvSource {
    /// Hands fastenv the receipt and the environment CCSD released for the
    /// same incarnation, as one type 71 `ActivationReceiptEnv` frame in the
    /// `present_receipt` query (ADR 0012, "Environment delivery"). fastenv
    /// refuses it unless the receipt, the release and its prepared record name
    /// the same incarnation and nonce, and sets the variables only at that
    /// incarnation's barrier release, after it consumed the receipt. The hex
    /// line holds the values: it is built, sent and zeroed here, and never
    /// logged.
    pub fn present_receipt_with_env(
        &self,
        receipt: &ActivationReceipt,
        release: &crate::runtime::EnvRelease,
    ) -> Result<(), PresentFault> {
        let mut rid = [0u8; 16];
        getrandom::fill(&mut rid).map_err(|_| PresentFault::Unavailable)?;
        let payload = release.frame_payload(receipt, rid);
        let hexed = zeroize::Zeroizing::new(hex::encode(&*payload));
        let v = self
            .call(json!({
                "query": "present_receipt",
                "incarnation": uuid_text(&release.incarnation_id),
                "receipt": hexed.as_str(),
            }))
            .map_err(|_| PresentFault::Unavailable)?;
        if v["ok"] == json!(true) {
            return Ok(());
        }
        Err(PresentFault::Refused(
            v["error"]["refusal"]["reason"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
                .unwrap_or("refused")
                .to_owned(),
        ))
    }
}

fn state_of(s: &str) -> IncarnationState {
    match s {
        "prepared" => IncarnationState::Prepared,
        "activating" | "running" => IncarnationState::Running,
        // Exited, stopping, failed, removed, uncertain, preparing, or a name
        // this client does not know: never liveness.
        _ => IncarnationState::Exited,
    }
}

fn hex_n<const N: usize>(v: &Value) -> Option<[u8; N]> {
    let s = v.as_str()?.replace('-', "");
    hex::decode(s).ok()?.try_into().ok()
}

impl LifecycleSource for FastenvSource {
    fn peer(&self) -> String {
        let Ok(s) = UnixStream::connect(&self.socket) else {
            return String::new();
        };
        match ccsd_peercred::peer_credentials(&s) {
            Ok(c) => format!("fastenv uid={} at {}", c.uid, self.socket.display()),
            Err(_) => String::new(),
        }
    }

    fn attest(&self, incarnation: &[u8; 16]) -> Result<PreparedRecord, SourceError> {
        let v = self.call(json!({"query": "attest", "incarnation": uuid_text(incarnation)}))?;
        if v["ok"] != json!(true) {
            return Err(if v["error"]["kind"] == json!("not_found") {
                SourceError::NotFound
            } else {
                SourceError::Unavailable
            });
        }
        let observed_at = (self.clock)();
        let r = &v["result"];
        let bad = || SourceError::Unavailable;
        let rec = PreparedRecord {
            // A missing identity reads as zeros, which the watcher refuses as
            // `IncompleteIdentity`.
            boot_id: hex_n(&r["boot_id"]).unwrap_or([0; 16]),
            pid: r["pid"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .unwrap_or(0),
            start_time: r["start_time"].as_u64().unwrap_or(0),
            cgroup: r["cgroup"].as_str().unwrap_or_default().to_owned(),
            domain: r["domain"].as_str().ok_or_else(bad)?.to_owned(),
            deployment: r["deployment"].as_str().ok_or_else(bad)?.to_owned(),
            service_id: hex_n(&r["service_id"]).ok_or_else(bad)?,
            generation: r["generation"].as_u64().ok_or_else(bad)?,
            incarnation_id: hex_n(&r["incarnation"]).ok_or_else(bad)?,
            digest: hex_n(&r["digest"]).ok_or_else(bad)?,
            nonce: hex_n(&r["nonce"]).ok_or_else(bad)?,
            state: state_of(r["state"].as_str().unwrap_or_default()),
            observed_at,
        };
        // The reply must be about the incarnation asked for.
        if &rec.incarnation_id != incarnation {
            return Err(SourceError::Unavailable);
        }
        Ok(rec)
    }

    fn snapshot(&self) -> Result<Snapshot, SourceError> {
        let v = self.call(json!({"query": "attest_snapshot"}))?;
        if v["ok"] != json!(true) {
            return Err(SourceError::Unavailable);
        }
        let observed_at = (self.clock)();
        let r = &v["result"];
        let seq = r["seq"].as_u64().ok_or(SourceError::Unavailable)?;
        let mut incarnations = std::collections::BTreeMap::new();
        for (k, s) in r["incarnations"]
            .as_object()
            .ok_or(SourceError::Unavailable)?
        {
            let id = hex_n(&Value::String(k.clone())).ok_or(SourceError::Unavailable)?;
            incarnations.insert(id, state_of(s.as_str().unwrap_or_default()));
        }
        Ok(Snapshot {
            seq,
            observed_at,
            incarnations,
        })
    }
}
