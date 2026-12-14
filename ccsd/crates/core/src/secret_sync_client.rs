//! The operator's side of `ccsd-ctl secret sync` and `secret retire`
//! (ADR 0041).
//!
//! `secret sync` talks to two cores: the source at `--from-socket` and the
//! target at `--to-socket`, usually an ssh-forwarded Unix socket. It carries
//! sealed entries from one to the other and never sees a value: every frame it
//! reads or writes holds ciphertext, store IDs, paths and versions. It reads
//! no value from an argument, a file, the environment or standard input, and
//! an argument that would carry one is refused by its name, never its text.
//!
//! Exit codes: 0 done, or every path `same` for `--check`; 1 drift, a refusal
//! or an unreachable socket; 2 a usage error, with nothing sent.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ccsd_protocol::sync_wire::{
    SyncExportWire, SyncImportWire, SyncOfferRequestWire, SyncOfferWire, SyncRowWire,
    SyncSourceListWire, SYNC_EXPORT_LIST, SYNC_EXPORT_REQUEST, SYNC_EXPORT_RUN, SYNC_OFFER_CHECK,
    SYNC_OFFER_LOOKUP, SYNC_OFFER_NEW, SYNC_ROW_ACTIVE, SYNC_ROW_HELD, SYNC_ROW_LOCAL,
    SYNC_ROW_RETIRED, SYNC_SOURCE_ACTIVE,
};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message};

use crate::runtime::{sync_key_hash, SyncFault};

/// Why a command did not finish.
#[derive(Debug)]
pub enum CommandError {
    /// The command line is wrong. Nothing was sent.
    Usage(String),
    /// A core could not be reached or refused, or a file could not be
    /// written. Exit 1.
    Core(String),
}

/// What a finished command prints on standard output, and its exit code.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub text: String,
    pub exit: u8,
}

/// The flags of `secret sync`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncArgs {
    pub from: PathBuf,
    pub to: PathBuf,
    pub prefix: String,
    pub owner_uid: u32,
    pub check: bool,
    pub adopt: bool,
    pub accept_source_incarnation: u64,
    pub revive: Vec<String>,
    pub request_out: Option<PathBuf>,
    pub bundle: Option<PathBuf>,
}

/// Flags that would carry a value. Refused by name.
const VALUE_FLAGS: [&str; 4] = ["--value", "--secret", "--password", "--material"];

fn value_flag(arg: &str) -> Option<&'static str> {
    let name = arg.split('=').next().unwrap_or(arg);
    VALUE_FLAGS
        .iter()
        .find(|f| name == **f || name == format!("{f}-file"))
        .copied()
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<SyncArgs, String> {
    let mut a = SyncArgs::default();
    let (mut from, mut to, mut prefix, mut owner) = (None, None, None, None);
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        if let Some(name) = value_flag(&flag) {
            return Err(format!(
                "secret sync takes no value: {name} is refused, values move only sealed between the two cores"
            ));
        }
        let mut value = |what: &str| it.next().ok_or_else(|| format!("{what} needs a value"));
        match flag.as_str() {
            "--from-socket" => from = Some(PathBuf::from(value("--from-socket")?)),
            "--to-socket" => to = Some(PathBuf::from(value("--to-socket")?)),
            "--prefix" => prefix = Some(value("--prefix")?),
            "--owner-uid" => {
                owner = Some(
                    value("--owner-uid")?
                        .parse::<u32>()
                        .map_err(|_| "--owner-uid needs a UID".to_string())?,
                )
            }
            "--check" => a.check = true,
            "--adopt" => a.adopt = true,
            "--accept-source-incarnation" => {
                a.accept_source_incarnation = value("--accept-source-incarnation")?
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--accept-source-incarnation needs a positive number")?
            }
            "--revive" => a.revive.push(value("--revive")?),
            "--request-out" => a.request_out = Some(PathBuf::from(value("--request-out")?)),
            "--bundle" => a.bundle = Some(PathBuf::from(value("--bundle")?)),
            _ => return Err("secret sync: an unexpected argument (not shown)".into()),
        }
    }
    a.from = from.ok_or("--from-socket is required")?;
    a.to = to.ok_or("--to-socket is required")?;
    a.prefix = prefix.ok_or("--prefix is required")?;
    a.owner_uid = owner.ok_or("--owner-uid is required")?;
    if a.request_out.is_some() && a.bundle.is_some() {
        return Err("--request-out and --bundle are two separate runs".into());
    }
    if a.check && (a.request_out.is_some() || a.bundle.is_some() || a.adopt) {
        return Err(
            "--check writes nothing: it takes no --request-out, --bundle or --adopt".into(),
        );
    }
    crate::runtime::secret_sync_check_prefix(&a.prefix)
        .map_err(|f| format!("--prefix is refused: {}", f.reason()))?;
    for r in &a.revive {
        if !crate::policy::is_valid_path(r) {
            return Err("--revive needs a valid secret path".into());
        }
    }
    Ok(a)
}

/// One connection to a core.
struct Conn {
    socket: PathBuf,
    stream: UnixStream,
    request_id: [u8; 16],
}

impl Conn {
    fn open(socket: &Path, timeout: Duration) -> Result<Conn, CommandError> {
        let unreachable = |e: std::io::Error| {
            CommandError::Core(format!(
                "cannot reach the ccsd at {}: {e}",
                socket.display()
            ))
        };
        let stream = UnixStream::connect(socket).map_err(unreachable)?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(unreachable)?;
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id)
            .map_err(|e| CommandError::Core(format!("no CSPRNG: {e}")))?;
        Ok(Conn {
            socket: socket.to_path_buf(),
            stream,
            request_id,
        })
    }

    fn send(&mut self, message: Message) -> Result<(), CommandError> {
        let request_id = self.request_id;
        write_frame(
            &mut self.stream,
            &Frame {
                request_id,
                message,
            },
        )
        .map_err(|e| {
            CommandError::Core(format!(
                "cannot reach the ccsd at {}: {e}",
                self.socket.display()
            ))
        })
    }

    fn recv(&mut self) -> Result<Message, CommandError> {
        let frame = read_frame(&mut self.stream).map_err(|e| {
            CommandError::Core(format!(
                "the ccsd at {} sent no reply: {e:?}",
                self.socket.display()
            ))
        })?;
        if frame.request_id != self.request_id && !matches!(frame.message, Message::Error(_)) {
            return Err(CommandError::Core(format!(
                "the ccsd at {} answered another request",
                self.socket.display()
            )));
        }
        Ok(frame.message)
    }

    fn call(&mut self, message: Message) -> Result<Message, CommandError> {
        self.send(message)?;
        self.recv()
    }
}

fn refused(socket: &Path, reply: Message) -> CommandError {
    let at = socket.display();
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    CommandError::Core(match reply {
        Message::Error(ErrorCode::Unauthorized) => {
            format!("refused: UID {uid} is not an --allow-uid of the ccsd at {at}")
        }
        Message::Error(ErrorCode::Unavailable) => {
            format!("refused: the ccsd at {at} has no store; start it with --store")
        }
        Message::Error(code) => format!("refused by the ccsd at {at}: {code:?}"),
        Message::RuntimeRefused { reason, .. } if reason == "Unauthorized" => format!(
            "refused by the ccsd at {at}: Unauthorized. UID {uid} is not an administrator there"
        ),
        Message::RuntimeRefused { reason, .. } => format!("refused by the ccsd at {at}: {reason}"),
        other => format!(
            "the ccsd at {at} sent an unexpected reply, message type {}",
            other.message_type()
        ),
    })
}

fn one(socket: &Path, message: Message, timeout: Duration) -> Result<Message, CommandError> {
    Conn::open(socket, timeout)?.call(message)
}

fn empty_offer() -> SyncOfferWire {
    SyncOfferWire {
        store_id: [0; 16],
        incarnation: 0,
        public_key: Vec::new(),
        expires_at: 0,
        rows: Vec::new(),
    }
}

fn source_list(a: &SyncArgs, timeout: Duration) -> Result<SyncSourceListWire, CommandError> {
    let reply = one(
        &a.from,
        Message::SyncExport {
            export: SyncExportWire {
                offer: empty_offer(),
                prefix: a.prefix.clone(),
                revive: Vec::new(),
                mode: SYNC_EXPORT_LIST,
                bundle: Vec::new(),
            },
        },
        timeout,
    )?;
    match reply {
        Message::SyncSourceList { list } => Ok(list),
        other => Err(refused(&a.from, other)),
    }
}

fn offer(
    a: &SyncArgs,
    mode: u8,
    key_hash: [u8; 32],
    timeout: Duration,
) -> Result<SyncOfferWire, CommandError> {
    let reply = one(
        &a.to,
        Message::SyncOfferRequest {
            request: SyncOfferRequestWire {
                prefix: a.prefix.clone(),
                mode,
                key_hash,
            },
        },
        timeout,
    )?;
    match reply {
        Message::SyncOffer { offer } => Ok(offer),
        other => Err(refused(&a.to, other)),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The `--check` state of one path.
pub fn check_state(
    source_store: &[u8; 16],
    source_incarnation: u64,
    source: Option<(u64, bool)>,
    target: Option<&SyncRowWire>,
) -> &'static str {
    let Some(t) = target else {
        return "behind";
    };
    if t.state == SYNC_ROW_LOCAL {
        return "local-no-provenance";
    }
    let Some((version, active)) = source else {
        return "absent-at-source";
    };
    if t.source_store_id != *source_store {
        return "behind";
    }
    if !active {
        return if t.state == SYNC_ROW_RETIRED {
            "same"
        } else {
            "retired-at-source"
        };
    }
    // The order of the version floor at the target: version, then incarnation.
    let pair = (version, source_incarnation);
    let held = (t.source_version, t.source_incarnation);
    match t.state {
        SYNC_ROW_RETIRED => "behind",
        _ if held > pair => "ahead-of-source",
        SYNC_ROW_ACTIVE if held == pair => "same",
        SYNC_ROW_HELD | SYNC_ROW_ACTIVE => "behind",
        _ => "behind",
    }
}

fn check(a: &SyncArgs, timeout: Duration) -> Result<Outcome, CommandError> {
    let list = source_list(a, timeout)?;
    let target = offer(a, SYNC_OFFER_CHECK, [0; 32], timeout)?;
    let mut paths: BTreeSet<&str> = BTreeSet::new();
    let source: BTreeMap<&str, (u64, bool)> = list
        .rows
        .iter()
        .map(|r| (r.path.as_str(), (r.version, r.state == SYNC_SOURCE_ACTIVE)))
        .collect();
    let rows: BTreeMap<&str, &SyncRowWire> =
        target.rows.iter().map(|r| (r.path.as_str(), r)).collect();
    paths.extend(source.keys());
    paths.extend(rows.keys());
    let mut text = String::new();
    let mut drift = false;
    for p in paths {
        // A path retired at the source and never at the target is no drift.
        if source.get(p).is_some_and(|s| !s.1) && !rows.contains_key(p) {
            continue;
        }
        let state = check_state(
            &list.store_id,
            list.incarnation,
            source.get(p).copied(),
            rows.get(p).copied(),
        );
        drift |= state != "same";
        text.push_str(&format!("{p} {state}\n"));
    }
    Ok(Outcome {
        text,
        exit: u8::from(drift),
    })
}

/// Runs `secret sync`.
pub fn sync(
    args: impl IntoIterator<Item = String>,
    timeout: Duration,
) -> Result<Outcome, CommandError> {
    let a = parse(args).map_err(CommandError::Usage)?;
    if a.check {
        return check(&a, timeout);
    }
    let list = source_list(&a, timeout)?;
    if !list.team && (a.request_out.is_some() || a.bundle.is_some()) {
        return Err(CommandError::Usage(
            "--request-out and --bundle are for a team-mode source; this source is in development mode".into(),
        ));
    }
    let (bundle, offer) = match &a.bundle {
        Some(file) => {
            let bytes = std::fs::read(file).map_err(|e| {
                CommandError::Core(format!("cannot read the bundle {}: {e}", file.display()))
            })?;
            let key_hash = crate::approval::Bundle::decode(&bytes)
                .ok()
                .and_then(|b| crate::approval::ApprovalRequest::decode(&b.request).ok())
                .and_then(|r| r.recipient_key_hash)
                .ok_or_else(|| {
                    CommandError::Core("the bundle is not a sync Export bundle".into())
                })?;
            (bytes, offer(&a, SYNC_OFFER_LOOKUP, key_hash, timeout)?)
        }
        None => (Vec::new(), offer(&a, SYNC_OFFER_NEW, [0; 32], timeout)?),
    };
    let key_hash = sync_key_hash(&offer.public_key);
    let mode = if a.request_out.is_some() {
        SYNC_EXPORT_REQUEST
    } else {
        SYNC_EXPORT_RUN
    };
    let mut src = Conn::open(&a.from, timeout)?;
    src.send(Message::SyncExport {
        export: SyncExportWire {
            offer: offer.clone(),
            prefix: a.prefix.clone(),
            revive: a.revive.clone(),
            mode,
            bundle,
        },
    })?;
    let exported = match src.recv()? {
        Message::SyncApprovalRequest { approval } => {
            let dir = a.request_out.as_ref().expect("request mode");
            let lines =
                crate::team_client::write_request_files(dir, &approval.request, &approval.payload)
                    .map_err(CommandError::Core)?;
            let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            text.push_str(&format!("recipient_key_hash {}\n", hex(&approval.key_hash)));
            return Ok(Outcome { text, exit: 0 });
        }
        Message::SyncExported { exported } => exported,
        other => return Err(refused(&a.from, other)),
    };
    let mut entries = Vec::new();
    for _ in 0..exported.count {
        match src.recv()? {
            Message::SyncEntry { entry } => entries.push(entry),
            other => return Err(refused(&a.from, other)),
        }
    }
    drop(src);
    let (source_store, source_incarnation) = (exported.store_id, exported.incarnation);
    let mut dst = Conn::open(&a.to, timeout)?;
    let reply = dst.call(Message::SyncImport {
        import: SyncImportWire {
            key_hash,
            source_store_id: exported.store_id,
            source_incarnation: exported.incarnation,
            sender_public: exported.sender_public,
            owner_uid: a.owner_uid,
            adopt: a.adopt,
            accept_source_incarnation: a.accept_source_incarnation,
            revive: a.revive.clone(),
            count: entries.len() as u64,
        },
    })?;
    if reply != Message::ControlOk {
        return Err(refused(&a.to, reply));
    }
    for entry in entries {
        let reply = dst.call(Message::SyncEntry { entry })?;
        if reply != Message::ControlOk {
            return Err(refused(&a.to, reply));
        }
    }
    match dst.call(Message::SyncCommit { key_hash })? {
        Message::SyncCommitted { committed } => Ok(Outcome {
            text: format!(
                "synced {}: {} installed, {} retired, target vault counter {}\n",
                a.prefix, committed.installed, committed.retired, committed.vault_counter
            ),
            exit: 0,
        }),
        other => Err(name_incarnations(
            refused(&a.to, other),
            &offer,
            &source_store,
            source_incarnation,
        )),
    }
}

/// An incarnation refusal names the source incarnation the target holds for
/// this source under the prefix and the one the source offers (ADR 0041).
fn name_incarnations(
    e: CommandError,
    offer: &SyncOfferWire,
    source_store: &[u8; 16],
    offered: u64,
) -> CommandError {
    let incarnation_fault = [
        SyncFault::SourceIncarnationNotAccepted,
        SyncFault::SourceIncarnationLower,
    ];
    match e {
        CommandError::Core(m) if incarnation_fault.iter().any(|f| m.ends_with(f.reason())) => {
            let held = offer
                .rows
                .iter()
                .filter(|r| r.state != SYNC_ROW_LOCAL && r.source_store_id == *source_store)
                .map(|r| r.source_incarnation)
                .max()
                .unwrap_or(0);
            CommandError::Core(format!(
                "{m}: the target holds source incarnation {held}, the source offers source incarnation {offered}"
            ))
        }
        other => other,
    }
}

/// Runs `secret retire --path P` against `socket`.
pub fn retire(
    socket: &Path,
    args: impl IntoIterator<Item = String>,
    timeout: Duration,
) -> Result<Outcome, CommandError> {
    let mut it = args.into_iter();
    let path = match (it.next().as_deref(), it.next(), it.next()) {
        (Some("--path"), Some(p), None) => p,
        _ => {
            return Err(CommandError::Usage(
                "secret retire takes --path PATH".into(),
            ))
        }
    };
    match one(
        socket,
        Message::SecretRetire { path: path.clone() },
        timeout,
    )? {
        Message::VaultVersion { version } => Ok(Outcome {
            text: format!("retired {path} version {version}\n"),
            exit: 0,
        }),
        other => Err(refused(socket, other)),
    }
}

/// The reason text of each sync refusal, for tests that match on it.
pub fn reason(f: SyncFault) -> &'static str {
    f.reason()
}
