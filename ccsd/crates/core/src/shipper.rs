//! The daemon's side of audit shipping (ADR 0024, feature
//! `ccsd-m5-audit-shipper-wire-and-daemon`).
//!
//! * [`serve`] answers the shipper's four messages (types 170 to 174) from the
//!   peer's kernel UID. Every rule is the runtime's own ([`crate::runtime`],
//!   `receipt_ops.rs`): the shipper UID may read signed audit records and
//!   submit receipts, and nothing else.
//! * [`ShipperSupervisor`] starts the `ccsd-audit-shipper` process under the
//!   configured UID, starts it again when it exits, and calls
//!   [`Runtime::receipt_tick`] every second so the 10 s alert and the 60 s
//!   denial are audited without a caller. The shipper keeps no durable state:
//!   it resumes from the acknowledged sequence core reports, and the sink takes
//!   the same bytes twice.
//! * [`AuditShipArgs`] holds the `ccsd` flags `--audit-shipper`,
//!   `--audit-shipper-bin`, `--audit-shipper-arg` and `--receipt-issuer-key`.
//!
//! The shipper program lives in `ccsd-audit` (it needs the sink client, and
//! that crate depends on this one), so its code is not in this crate.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ccsd_protocol::audit_wire::{
    AuditBatchWire, AuditEpochWire, AuditRecordWire, AuditStatusWire, HEALTH_ALERT, HEALTH_DENY,
    HEALTH_OK, TRUST_DEVELOPMENT_SHIPPER_ACK, TRUST_RECEIPTS,
};
use ccsd_protocol::Message;
use serde::Deserialize;

use crate::broker_supervisor::{launch_path, ChildCommand, LaunchPath, LaunchRefusal, Log};
use crate::monitor_supervisor::{terminate, RESTART_BACKOFF_MAX, RESTART_BACKOFF_MIN};
use crate::platform::Profile;
use crate::receipt::{Health, PinnedKey, Trust};
use crate::runtime::{ReceiptSetup, Refusal, Runtime};

/// Answers one shipper message from `uid`, the kernel UID of the peer.
pub fn serve(rt: &Runtime, uid: u32, message: Message) -> Result<Message, Refusal> {
    match message {
        Message::AuditPull { after, max } => {
            let b = rt.audit_pull(uid, after, max as usize)?;
            Ok(Message::AuditBatch {
                batch: AuditBatchWire {
                    store_id: b.store_id,
                    incarnation: b.incarnation,
                    epoch: b.epoch,
                    head: b.head,
                    acknowledged: b.acknowledged,
                    records: b
                        .records
                        .into_iter()
                        .map(|r| AuditRecordWire {
                            bytes: r.bytes,
                            signature: r.signature,
                        })
                        .collect(),
                },
            })
        }
        Message::AuditEpochsRequest => Ok(Message::AuditEpochs {
            epochs: rt
                .audit_epochs(uid)?
                .into_iter()
                .map(|e| AuditEpochWire {
                    store_id: e.store_id,
                    incarnation: e.incarnation,
                    epoch: e.epoch,
                    audit_key: e.audit_key,
                    prev_head: e.prev_head,
                    records: e.records,
                    head_hash: e.head_hash,
                })
                .collect(),
        }),
        Message::AuditKeyRotate => Ok(Message::AuditEpochs {
            epochs: rt
                .rotate_audit_key(uid)?
                .into_iter()
                .map(|e| AuditEpochWire {
                    store_id: e.store_id,
                    incarnation: e.incarnation,
                    epoch: e.epoch,
                    audit_key: e.audit_key,
                    prev_head: e.prev_head,
                    records: e.records,
                    head_hash: e.head_hash,
                })
                .collect(),
        }),
        Message::AuditHistoryPull { epoch, after, max } => {
            let b = rt.audit_history(uid, epoch, after, max as usize)?;
            Ok(Message::AuditBatch {
                batch: AuditBatchWire {
                    store_id: b.store_id,
                    incarnation: b.incarnation,
                    epoch: b.epoch,
                    head: b.head,
                    acknowledged: b.acknowledged,
                    records: b
                        .records
                        .into_iter()
                        .map(|r| AuditRecordWire {
                            bytes: r.bytes,
                            signature: r.signature,
                        })
                        .collect(),
                },
            })
        }
        Message::ReceiptSubmit { receipt, signature } => rt
            .submit_receipt(uid, &receipt, signature)
            .map(|_| Message::ControlOk),
        Message::ShipperAck { sequence } => {
            rt.shipper_ack(uid, sequence).map(|_| Message::ControlOk)
        }
        Message::AuditStatusRequest => {
            let s = rt.audit_status(uid)?;
            Ok(Message::AuditStatus {
                status: AuditStatusWire {
                    acknowledged: s.acknowledged,
                    head: s.head,
                    journal_percent: s.journal.percent,
                    health: match s.health {
                        Health::Ok => HEALTH_OK,
                        Health::Alert => HEALTH_ALERT,
                        Health::Deny => HEALTH_DENY,
                    },
                    trust: match s.trust {
                        Trust::Receipts => TRUST_RECEIPTS,
                        Trust::DevelopmentShipperAck => TRUST_DEVELOPMENT_SHIPPER_ACK,
                    },
                },
            })
        }
        _ => Err(Refusal::Unauthorized),
    }
}

/// Whether `m` is one of the messages [`serve`] answers.
pub fn is_shipper_request(m: &Message) -> bool {
    matches!(
        m,
        Message::AuditPull { .. }
            | Message::ReceiptSubmit { .. }
            | Message::ShipperAck { .. }
            | Message::AuditStatusRequest
            | Message::AuditEpochsRequest
            | Message::AuditHistoryPull { .. }
    )
}

/// The one `--audit-shipper` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShipperSpec {
    pub uid: u32,
    pub gid: Option<u32>,
    /// The sink's socket (`ccsd-audit-sink`).
    pub sink_socket: PathBuf,
    /// The independent verifier's socket. Without it the shipper has no receipt
    /// to return and only the development trust can advance.
    pub verifier_socket: Option<PathBuf>,
    /// The UID the independent verifier runs under. It may read the stream
    /// epochs and their audit keys from core's socket (ADR 0032).
    pub verifier_uid: Option<u32>,
    pub poll_ms: u64,
}

impl ShipperSpec {
    /// The arguments of the `ccsd-audit-shipper` process.
    pub fn args(&self, core_socket: &Path) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec![
            "--core-socket".into(),
            core_socket.into(),
            "--sink".into(),
            self.sink_socket.clone().into(),
            "--poll-ms".into(),
            self.poll_ms.to_string().into(),
        ];
        if let Some(v) = &self.verifier_socket {
            a.push("--verifier".into());
            a.push(v.clone().into());
        }
        a
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShipperFile {
    uid: u32,
    #[serde(default)]
    gid: Option<u32>,
    sink_socket: PathBuf,
    #[serde(default)]
    verifier_socket: Option<PathBuf>,
    #[serde(default)]
    verifier_uid: Option<u32>,
    #[serde(default)]
    poll_ms: Option<u64>,
}

/// Reads and checks one `--audit-shipper` file: JSON, unknown fields refused.
pub fn spec_from_file(file: &str) -> Result<ShipperSpec, String> {
    let bad = |e: String| format!("--audit-shipper {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let f: ShipperFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if f.verifier_uid == Some(0) {
        return Err(bad("verifier_uid is never root (0)".into()));
    }
    if f.uid == 0 || f.gid == Some(0) {
        return Err(bad("uid and gid are never root (0)".into()));
    }
    for (name, p) in [
        ("sink_socket", Some(&f.sink_socket)),
        ("verifier_socket", f.verifier_socket.as_ref()),
    ] {
        if p.is_some_and(|p| !p.is_absolute()) {
            return Err(bad(format!("{name} must be an absolute path")));
        }
    }
    let poll_ms = f.poll_ms.unwrap_or(200);
    if poll_ms == 0 {
        return Err(bad("poll_ms must be positive".into()));
    }
    Ok(ShipperSpec {
        uid: f.uid,
        gid: f.gid,
        sink_socket: f.sink_socket,
        verifier_socket: f.verifier_socket,
        verifier_uid: f.verifier_uid,
        poll_ms,
    })
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// The audit shipper's program name, looked up next to this executable.
pub(crate) const SHIPPER_PROGRAM: &str = "ccsd-audit-shipper";

/// The path of `name` next to this executable, whether or not it exists.
pub(crate) fn sibling_path(name: &str) -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|me| me.with_file_name(name))
}

/// `ccsd-audit-shipper` or another program next to this executable.
pub fn sibling_bin(name: &str, flag: &str) -> Result<PathBuf, String> {
    let me =
        std::env::current_exe().map_err(|e| format!("{flag}: cannot find this executable: {e}"))?;
    let p = me.with_file_name(name);
    if !p.is_file() {
        return Err(format!("{flag}: no program at {}; name one", p.display()));
    }
    Ok(p)
}

/// One value of a leading argument flag, such as `--pg-broker-arg`. It is
/// passed to the child as written. Nothing splits it, and no shell runs.
pub(crate) fn leading_arg(flag: &str, value: String) -> Result<OsString, String> {
    if value.is_empty() {
        return Err(format!("{flag} needs an argument that is not empty"));
    }
    Ok(value.into())
}

/// The refusal of a leading argument for the default program, which takes none.
pub(crate) fn leading_needs_bin(arg_flag: &str, bin_flag: &str) -> String {
    format!("{arg_flag} needs {bin_flag}: the default program takes no leading argument")
}

/// The audit shipping flags of `ccsd`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditShipArgs {
    spec: Option<ShipperSpec>,
    bin: Option<PathBuf>,
    /// Arguments put before the shipper's own. They need `bin`.
    leading: Vec<OsString>,
    issuers: Vec<PinnedKey>,
    profile: Profile,
    #[cfg(feature = "test-defeat-receipt-trust")]
    defeat: bool,
    #[cfg(feature = "test-defeat-receipt-trust")]
    defeat_hash: bool,
    #[cfg(feature = "test-defeat-receipt-trust")]
    defeat_keep: Vec<PinnedKey>,
}

impl AuditShipArgs {
    pub fn is_flag(flag: &str) -> bool {
        matches!(
            flag,
            "--audit-shipper"
                | "--audit-shipper-bin"
                | "--audit-shipper-arg"
                | "--receipt-issuer-key"
                | "--test-defeat-receipt-trust"
                | "--test-defeat-receipt-hash-match"
                | "--test-defeat-retired-receipt-key"
        )
    }

    /// Takes one flag of [`AuditShipArgs::is_flag`]. Returns its name.
    pub fn take(
        &mut self,
        flag: &str,
        value: &mut dyn FnMut() -> Result<String, String>,
    ) -> Result<&'static str, String> {
        match flag {
            "--audit-shipper" => {
                if self.spec.is_some() {
                    return Err("--audit-shipper is given twice".into());
                }
                self.spec = Some(spec_from_file(&value()?)?);
                Ok("--audit-shipper")
            }
            "--audit-shipper-bin" => {
                if self.bin.is_some() {
                    return Err("--audit-shipper-bin is given twice".into());
                }
                self.bin = Some(PathBuf::from(value()?));
                Ok("--audit-shipper-bin")
            }
            "--audit-shipper-arg" => {
                self.leading
                    .push(leading_arg("--audit-shipper-arg", value()?)?);
                Ok("--audit-shipper-arg")
            }
            "--receipt-issuer-key" => {
                let v = value()?;
                let pin = v
                    .split_once(':')
                    .and_then(|(id, k)| {
                        Some(PinnedKey {
                            key_id: unhex(id)?,
                            public_key: unhex(k)?,
                        })
                    })
                    .ok_or_else(|| {
                        format!("--receipt-issuer-key must be HEX32:HEX64 (key id, public key), got {v:?}")
                    })?;
                if self.issuers.iter().any(|p| p.key_id == pin.key_id) {
                    return Err("--receipt-issuer-key: the key id is given twice".into());
                }
                self.issuers.push(pin);
                Ok("--receipt-issuer-key")
            }
            #[cfg(feature = "test-defeat-receipt-trust")]
            "--test-defeat-receipt-trust" => {
                self.defeat = true;
                Ok("--test-defeat-receipt-trust")
            }
            #[cfg(feature = "test-defeat-receipt-trust")]
            "--test-defeat-receipt-hash-match" => {
                self.defeat_hash = true;
                Ok("--test-defeat-receipt-hash-match")
            }
            #[cfg(feature = "test-defeat-receipt-trust")]
            "--test-defeat-retired-receipt-key" => {
                let v = value()?;
                let pin = v
                    .split_once(':')
                    .and_then(|(id, k)| {
                        Some(PinnedKey {
                            key_id: unhex(id)?,
                            public_key: unhex(k)?,
                        })
                    })
                    .ok_or_else(|| format!("--test-defeat-retired-receipt-key: bad value {v:?}"))?;
                self.defeat_keep.push(pin);
                Ok("--test-defeat-retired-receipt-key")
            }
            other => Err(format!("unknown argument {other:?}")),
        }
    }

    /// Checks the flags against each other and the profile.
    pub fn check(&mut self, allowed_uids: &BTreeSet<u32>, profile: Profile) -> Result<(), String> {
        self.profile = profile;
        if !self.leading.is_empty() && self.bin.is_none() {
            return Err(leading_needs_bin(
                "--audit-shipper-arg",
                "--audit-shipper-bin",
            ));
        }
        match &self.spec {
            None => {
                if !self.issuers.is_empty() || self.bin.is_some() {
                    return Err(
                        "--receipt-issuer-key and --audit-shipper-bin need --audit-shipper".into(),
                    );
                }
                if profile == Profile::Hardened {
                    return Err("--profile hardened needs --audit-shipper and a pinned \
                                --receipt-issuer-key (ADR 0011)"
                        .into());
                }
            }
            Some(s) => {
                if !allowed_uids.contains(&s.uid) {
                    return Err(format!(
                        "--audit-shipper: uid {} is not an --allow-uid",
                        s.uid
                    ));
                }
                if let Some(v) = s.verifier_uid.filter(|v| !allowed_uids.contains(v)) {
                    return Err(format!(
                        "--audit-shipper: verifier_uid {v} is not an --allow-uid"
                    ));
                }
                if profile == Profile::Hardened && self.issuers.is_empty() {
                    return Err("--profile hardened needs a pinned --receipt-issuer-key: \
                                core never trusts the shipper's own acknowledgement there"
                        .into());
                }
            }
        }
        Ok(())
    }

    /// The runtime's receipt setup. With a pinned issuer key only verified
    /// receipts advance the sequence. Without one the development trust of the
    /// shipper's own acknowledgement applies, and the audit stream declares it.
    pub fn receipt_setup(&self) -> Option<ReceiptSetup> {
        let s = self.spec.as_ref()?;
        Some(ReceiptSetup {
            pinned: self.issuers.clone(),
            trust: if self.issuers.is_empty() {
                Trust::DevelopmentShipperAck
            } else {
                Trust::Receipts
            },
            profile: self.profile,
            shippers: BTreeSet::from([s.uid]),
            verifiers: s.verifier_uid.into_iter().collect(),
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: self.defeat,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: self.defeat_hash,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: self.defeat_keep.clone(),
        })
    }

    /// The program the daemon will run as the shipper, when one is set: the
    /// `--audit-shipper-bin` path, or `ccsd-audit-shipper` next to this
    /// executable. The hardened install check requires it to belong to root
    /// (review finding I2). It is not checked to exist here. A leading argument
    /// (`--audit-shipper-arg`) is not a path and is never in it.
    pub fn program(&self) -> Option<PathBuf> {
        self.spec.as_ref()?;
        self.bin.clone().or_else(|| sibling_path(SHIPPER_PROGRAM))
    }

    /// The shipper to start and its command, checked startable under its UID
    /// before the store is touched.
    pub fn plan(&self) -> Result<Option<(ShipperSpec, ChildCommand)>, String> {
        let Some(s) = &self.spec else {
            return Ok(None);
        };
        launch_path(s.uid, s.gid).map_err(|why| format!("--audit-shipper: {why}"))?;
        let program = match &self.bin {
            Some(b) => b.clone(),
            None => sibling_bin(SHIPPER_PROGRAM, "--audit-shipper-bin")?,
        };
        let command = ChildCommand {
            program,
            leading: self.leading.clone(),
        };
        Ok(Some((s.clone(), command)))
    }
}

struct Shared {
    core_socket: PathBuf,
    command: ChildCommand,
    spec: ShipperSpec,
    path: LaunchPath,
    log: Log,
    stop: AtomicBool,
    wake: (Mutex<()>, Condvar),
    starts: Mutex<u64>,
}

/// Starts and supervises the shipper process, and ticks the receipt deadline.
pub struct ShipperSupervisor {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ShipperSupervisor {
    pub fn start(
        core_socket: PathBuf,
        command: ChildCommand,
        spec: ShipperSpec,
        runtime: Arc<Runtime>,
        log: Log,
    ) -> Result<Self, LaunchRefusal> {
        let path = launch_path(spec.uid, spec.gid)?;
        let shared = Arc::new(Shared {
            core_socket,
            command,
            spec,
            path,
            log,
            stop: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
            starts: Mutex::new(0),
        });
        let mut threads = Vec::new();
        let s = Arc::clone(&shared);
        if let Ok(h) = std::thread::Builder::new()
            .name("ccsd-audit-shipper".into())
            .spawn(move || supervise(&s))
        {
            threads.push(h);
        }
        let s = Arc::clone(&shared);
        if let Ok(h) = std::thread::Builder::new()
            .name("ccsd-receipt-tick".into())
            .spawn(move || {
                while !s.stop.load(Ordering::SeqCst) {
                    let _ = runtime.receipt_tick();
                    nap(&s, Duration::from_secs(1));
                }
            })
        {
            threads.push(h);
        }
        Ok(Self {
            shared,
            threads: Mutex::new(threads),
        })
    }

    /// How many times the shipper was started.
    pub fn starts(&self) -> u64 {
        *self.shared.starts.lock().unwrap()
    }

    /// Stops the shipper and both threads.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        drop(self.shared.wake.0.lock().unwrap());
        self.shared.wake.1.notify_all();
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in threads {
            let _ = h.join();
        }
    }
}

impl Drop for ShipperSupervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn nap(s: &Shared, d: Duration) {
    let (m, cv) = &s.wake;
    let g = m.lock().unwrap();
    if !s.stop.load(Ordering::SeqCst) {
        let _ = cv.wait_timeout(g, d);
    }
}

fn spawn(s: &Shared) -> std::io::Result<Child> {
    let mut cmd = Command::new(&s.command.program);
    cmd.args(&s.command.leading)
        .args(s.spec.args(&s.core_socket))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let switch = match s.path {
        LaunchPath::SameUid => None,
        LaunchPath::SetUid { gid } => Some((gid, s.spec.uid)),
    };
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions (setgroups, setgid, setuid, prctl).
    unsafe {
        cmd.pre_exec(move || {
            if let Some((gid, uid)) = switch {
                if libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

fn supervise(s: &Shared) {
    let mut backoff = RESTART_BACKOFF_MIN;
    while !s.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        match spawn(s) {
            Ok(mut child) => {
                let pid = child.id();
                let n = {
                    let mut n = s.starts.lock().unwrap();
                    *n += 1;
                    *n
                };
                (s.log)(&format!("audit shipper: started pid {pid} (start {n})"));
                loop {
                    if s.stop.load(Ordering::SeqCst) {
                        terminate(&mut child);
                        return;
                    }
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            (s.log)(&format!("audit shipper: pid {pid} exited ({st})"));
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                        Err(e) => {
                            (s.log)(&format!("audit shipper: cannot wait: {e}"));
                            terminate(&mut child);
                            break;
                        }
                    }
                }
            }
            Err(e) => (s.log)(&format!("audit shipper: cannot start: {e}")),
        }
        if started.elapsed() >= Duration::from_secs(30) {
            backoff = RESTART_BACKOFF_MIN;
        }
        nap(s, backoff);
        backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(a: &mut AuditShipArgs, flag: &str, v: &str) -> Result<&'static str, String> {
        let v = v.to_string();
        a.take(flag, &mut || Ok(v.clone()))
    }

    fn spec_file(body: &str) -> (tempfile::TempDir, String) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.json");
        std::fs::write(&p, body).unwrap();
        let s = p.display().to_string();
        (d, s)
    }

    const KEY: &str = "00000000000000000000000000000001:\
        0000000000000000000000000000000000000000000000000000000000000002";

    #[test]
    fn a_spec_file_is_checked() {
        let ok = r#"{"uid":1000,"sink_socket":"/s"}"#;
        let (_d, f) = spec_file(ok);
        let s = spec_from_file(&f).unwrap();
        assert_eq!((s.uid, s.poll_ms, s.verifier_socket), (1000, 200, None));
        for bad in [
            r#"{"uid":0,"sink_socket":"/s"}"#,
            r#"{"uid":1,"sink_socket":"rel"}"#,
            r#"{"uid":1,"sink_socket":"/s","poll_ms":0}"#,
            r#"{"uid":1,"sink_socket":"/s","extra":1}"#,
        ] {
            let (_d, f) = spec_file(bad);
            assert!(spec_from_file(&f).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_flags_are_checked_against_each_other_and_the_profile() {
        let uids = BTreeSet::from([1000]);
        let (_d, f) = spec_file(r#"{"uid":1000,"sink_socket":"/s"}"#);
        let mut a = AuditShipArgs::default();
        take(&mut a, "--receipt-issuer-key", KEY).unwrap();
        assert!(
            a.check(&uids, Profile::Development).is_err(),
            "key needs a shipper"
        );
        assert!(
            take(&mut a, "--receipt-issuer-key", KEY).is_err(),
            "duplicate key id"
        );
        assert!(take(&mut a, "--receipt-issuer-key", "zz").is_err());

        let mut a = AuditShipArgs::default();
        take(&mut a, "--audit-shipper", &f).unwrap();
        assert!(take(&mut a, "--audit-shipper", &f).is_err());
        assert!(
            a.check(&BTreeSet::new(), Profile::Development).is_err(),
            "uid not allowed"
        );
        assert!(
            a.check(&uids, Profile::Hardened).is_err(),
            "hardened needs a key"
        );
        a.check(&uids, Profile::Development).unwrap();
        assert_eq!(
            a.receipt_setup().unwrap().trust,
            Trust::DevelopmentShipperAck
        );
        take(&mut a, "--receipt-issuer-key", KEY).unwrap();
        a.check(&uids, Profile::Hardened).unwrap();
        assert_eq!(a.receipt_setup().unwrap().trust, Trust::Receipts);

        let mut none = AuditShipArgs::default();
        assert!(none.check(&uids, Profile::Hardened).is_err());
        none.check(&uids, Profile::Development).unwrap();
        assert!(none.receipt_setup().is_none());
    }
}
