// org_vm_guest.rs — the host/guest contract of the optional `fastenv-ext-vm` org VM profile.
//
// Canonical docs:
//   - crates/fastenv/docs/ext-vm-design.md, sections "Host and guest transport" and
//     "Host and guest authentication"
//   - crates/fastenv/docs/service-seam.md, "Capability and refusal matrix" (org VM rows)
//
// Plan: fastenv-ext-vm-per-org
// Status: contract and refusal paths, proven in process and against a stand-in VMM. NO guest
//         kernel has booted, no Firecracker has run, and the real guest image does not contain
//         this agent. `GuestAgent` is the code the guest image must run, written so that it can
//         be tested on the host. Until a real guest runs it and a handshake with it is observed,
//         the `HostGuestTransport` prerequisite stays missing (`classify_host` reports it), and
//         the profile stays unsupported. Nothing here is protected or production evidence.
//
// What is in this module.
//   - `ChannelKey`: a 32-byte per-boot key drawn from the kernel.
//   - `ConfigDrive`: the read-only identity drive. It carries the org, the generation, the volume
//     canary and the key. It never travels in argv, the environment or the kernel command line.
//   - Frames: org, generation, direction, counter, bounded body, HMAC-SHA256 (`hmac` with
//     `sha2`, bought, never hand-written: "Buy versus build" step 5). A wrong org, an old
//     generation, a replayed counter, a bad tag or an oversize frame is refused and closes the
//     connection.
//   - `GuestAgent`: the guest side. It serves a small control vocabulary (`ping`, `identity`,
//     `verify_volume`). Any other operation, including running a workload, is answered
//     `unsupported`. The workload container runner is not implemented by this feature.
//   - `GuestChannel`: the host side. It performs Firecracker's host-initiated vsock handshake
//     (`CONNECT <port>` then `OK <port>`) and exchanges frames under a deadline.
//
// The channel carries control frames only. It never carries a workload credential: CCSD stays
// the credential authority.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The largest frame body either side accepts. A bigger frame is refused before it is read.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The key length. It is read from the kernel, never derived from the org or the generation.
pub const KEY_BYTES: usize = 32;
const TAG_BYTES: usize = 32;
const CONFIG_DRIVE_BYTES: usize = 4096;
const CONFIG_DRIVE_MAGIC: &str = "FASTENV-ORG-CONFIG v1\n";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a frame or a connection was refused. Every variant closes the connection.
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    #[error("frame authentication failed")]
    BadTag,
    #[error("frame names org '{frame}', this side is org '{own}'")]
    WrongOrg { frame: String, own: String },
    #[error("frame carries generation {frame}, this side is generation {own}")]
    WrongGeneration { frame: u64, own: u64 },
    #[error("frame counter {counter} is not above the last accepted {last}")]
    Replay { counter: u64, last: u64 },
    #[error("frame has the wrong direction")]
    WrongDirection,
    #[error("frame of {0} bytes exceeds the bound of {MAX_BODY_BYTES}")]
    TooLarge(usize),
    #[error("the deadline passed")]
    Deadline,
    #[error("the peer closed the connection")]
    Closed,
    #[error("malformed frame: {0}")]
    Malformed(String),
    #[error("the guest refused the handshake: {0}")]
    HandshakeRefused(String),
    #[error("transport error: {0}")]
    Io(String),
}

fn io_error(e: io::Error) -> ChannelError {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ChannelError::Deadline,
        io::ErrorKind::UnexpectedEof => ChannelError::Closed,
        _ => ChannelError::Io(e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Key
// ---------------------------------------------------------------------------

/// The per-boot key. It is drawn from `/dev/urandom` and is redacted from `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelKey([u8; KEY_BYTES]);

impl std::fmt::Debug for ChannelKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelKey(<redacted>)")
    }
}

impl ChannelKey {
    pub fn generate() -> io::Result<Self> {
        let mut b = [0u8; KEY_BYTES];
        File::open("/dev/urandom")?.read_exact(&mut b)?;
        Ok(Self(b))
    }
    pub fn from_bytes(b: [u8; KEY_BYTES]) -> Self {
        Self(b)
    }
    fn mac(&self) -> HmacSha256 {
        HmacSha256::new_from_slice(&self.0).expect("HMAC accepts any key length")
    }
}

// ---------------------------------------------------------------------------
// Config drive
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct ConfigDriveDoc {
    org: String,
    generation: u64,
    canary: String,
    key: String,
}

/// The read-only identity drive the guest reads at start. One per boot, in the org's own
/// directory. It is a raw block of 4096 bytes: a magic line, a JSON document, zero padding. The
/// guest image must read exactly this layout. That reader is part of the guest image and has not
/// been observed running (see the module header).
#[derive(Clone, Debug)]
pub struct ConfigDrive {
    pub org: String,
    pub generation: u64,
    pub canary: String,
    pub key: ChannelKey,
}

impl ConfigDrive {
    pub fn encode(&self) -> Vec<u8> {
        let doc = ConfigDriveDoc {
            org: self.org.clone(),
            generation: self.generation,
            canary: self.canary.clone(),
            key: hex::encode(self.key.0),
        };
        let mut b = CONFIG_DRIVE_MAGIC.as_bytes().to_vec();
        b.extend(serde_json::to_vec(&doc).expect("plain struct"));
        b.push(b'\n');
        assert!(b.len() <= CONFIG_DRIVE_BYTES, "config drive document fits");
        b.resize(CONFIG_DRIVE_BYTES, 0);
        b
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ChannelError> {
        let text = bytes
            .strip_prefix(CONFIG_DRIVE_MAGIC.as_bytes())
            .ok_or_else(|| ChannelError::Malformed("not an org config drive: bad magic".into()))?;
        let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        let doc: ConfigDriveDoc = serde_json::from_slice(&text[..end])
            .map_err(|e| ChannelError::Malformed(format!("config drive document: {e}")))?;
        let key = hex::decode(&doc.key)
            .ok()
            .and_then(|v| <[u8; KEY_BYTES]>::try_from(v).ok())
            .ok_or_else(|| ChannelError::Malformed("config drive key is not 32 bytes".into()))?;
        Ok(Self {
            org: doc.org,
            generation: doc.generation,
            canary: doc.canary,
            key: ChannelKey(key),
        })
    }

    /// Write the drive at `path`, mode 0400. An existing file (from a previous boot) is replaced,
    /// so an old key never survives a boot.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let _ = fs::remove_file(path);
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o400)
            .open(path)?;
        f.write_all(&self.encode())?;
        f.sync_all()
    }

    pub fn read(path: &Path) -> Result<Self, ChannelError> {
        let mut buf = vec![0u8; CONFIG_DRIVE_BYTES];
        File::open(path)
            .and_then(|mut f| f.read_exact(&mut buf))
            .map_err(io_error)?;
        Self::decode(&buf)
    }
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Request = 0,
    Reply = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub org: String,
    pub generation: u64,
    pub direction: Direction,
    pub counter: u64,
    pub body: Vec<u8>,
}

fn signed_part(org: &str, generation: u64, dir: Direction, counter: u64, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(org.len() + body.len() + 24);
    m.push(org.len() as u8);
    m.extend_from_slice(org.as_bytes());
    m.extend_from_slice(&generation.to_be_bytes());
    m.push(dir as u8);
    m.extend_from_slice(&counter.to_be_bytes());
    m.extend_from_slice(body);
    m
}

/// Write one frame: a four-byte big-endian length, the signed part, then the 32-byte tag.
pub fn write_frame(
    w: &mut impl Write,
    key: &ChannelKey,
    org: &str,
    generation: u64,
    dir: Direction,
    counter: u64,
    body: &[u8],
) -> Result<(), ChannelError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(ChannelError::TooLarge(body.len()));
    }
    if org.is_empty() || org.len() > 255 {
        return Err(ChannelError::Malformed("org length".into()));
    }
    let part = signed_part(org, generation, dir, counter, body);
    let mut mac = key.mac();
    mac.update(&part);
    let tag = mac.finalize().into_bytes();
    let mut out = Vec::with_capacity(4 + part.len() + TAG_BYTES);
    out.extend_from_slice(&((part.len() + TAG_BYTES) as u32).to_be_bytes());
    out.extend_from_slice(&part);
    out.extend_from_slice(&tag);
    w.write_all(&out).map_err(io_error)?;
    w.flush().map_err(io_error)
}

/// Reads and checks frames for one side. It owns the replay state: the last accepted counter.
pub struct FrameReader {
    key: ChannelKey,
    org: String,
    generation: u64,
    expect: Direction,
    last: u64,
}

impl FrameReader {
    pub fn new(key: ChannelKey, org: &str, generation: u64, expect: Direction) -> Self {
        Self {
            key,
            org: org.to_string(),
            generation,
            expect,
            last: 0,
        }
    }

    pub fn last_counter(&self) -> u64 {
        self.last
    }

    /// Read one frame. The length is bounded before any allocation. The tag is checked in
    /// constant time before any field is trusted. The counter is committed only when every check
    /// passes, so a refused frame leaves the replay state as it was.
    pub fn read(&mut self, r: &mut impl Read) -> Result<Frame, ChannelError> {
        let mut len = [0u8; 4];
        r.read_exact(&mut len).map_err(io_error)?;
        let len = u32::from_be_bytes(len) as usize;
        // org length byte + org (1 at least) + generation + direction + counter + tag
        let min = 1 + 1 + 8 + 1 + 8 + TAG_BYTES;
        let max = min + 254 + MAX_BODY_BYTES;
        if len > max {
            return Err(ChannelError::TooLarge(len));
        }
        if len < min {
            return Err(ChannelError::Malformed("frame too short".into()));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).map_err(io_error)?;
        let (part, tag) = buf.split_at(len - TAG_BYTES);
        let mut mac = self.key.mac();
        mac.update(part);
        mac.verify_slice(tag).map_err(|_| ChannelError::BadTag)?;

        let org_len = part[0] as usize;
        let need = 1 + org_len + 8 + 1 + 8;
        if org_len == 0 || part.len() < need {
            return Err(ChannelError::Malformed("frame header".into()));
        }
        let org = std::str::from_utf8(&part[1..1 + org_len])
            .map_err(|_| ChannelError::Malformed("org is not utf-8".into()))?
            .to_string();
        let mut at = 1 + org_len;
        let generation = u64::from_be_bytes(part[at..at + 8].try_into().unwrap());
        at += 8;
        let direction = match part[at] {
            0 => Direction::Request,
            1 => Direction::Reply,
            _ => return Err(ChannelError::Malformed("direction".into())),
        };
        at += 1;
        let counter = u64::from_be_bytes(part[at..at + 8].try_into().unwrap());
        at += 8;
        let body = part[at..].to_vec();
        if body.len() > MAX_BODY_BYTES {
            return Err(ChannelError::TooLarge(body.len()));
        }
        if org != self.org {
            return Err(ChannelError::WrongOrg {
                frame: org,
                own: self.org.clone(),
            });
        }
        if generation != self.generation {
            return Err(ChannelError::WrongGeneration {
                frame: generation,
                own: self.generation,
            });
        }
        if direction != self.expect {
            return Err(ChannelError::WrongDirection);
        }
        if self.expect == Direction::Request && counter <= self.last {
            return Err(ChannelError::Replay {
                counter,
                last: self.last,
            });
        }
        if self.expect == Direction::Request {
            self.last = counter;
        }
        Ok(Frame {
            org,
            generation,
            direction,
            counter,
            body,
        })
    }
}

// ---------------------------------------------------------------------------
// Guest agent
// ---------------------------------------------------------------------------

/// The guest side. The guest image runs this over its vsock listener. Its replay state lives in
/// the agent, not in a connection, so a replay on a new connection is refused too.
pub struct GuestAgent {
    drive: ConfigDrive,
    reader: FrameReader,
}

impl GuestAgent {
    pub fn new(drive: ConfigDrive) -> Self {
        let reader = FrameReader::new(
            drive.key.clone(),
            &drive.org,
            drive.generation,
            Direction::Request,
        );
        Self { drive, reader }
    }

    /// Answer one request body. The vocabulary is closed: anything else is `unsupported`.
    pub fn handle(&self, body: &[u8]) -> Value {
        let Ok(req) = serde_json::from_slice::<Value>(body) else {
            return json!({ "ok": false, "error": "malformed-request" });
        };
        match req.get("op").and_then(Value::as_str) {
            Some("ping") => json!({ "ok": true, "op": "ping" }),
            Some("identity") => json!({
                "ok": true,
                "org": self.drive.org,
                "generation": self.drive.generation,
            }),
            Some("verify_volume") => {
                let Some(path) = req.get("path").and_then(Value::as_str) else {
                    return json!({ "ok": false, "error": "malformed-request" });
                };
                match crate::org_vm::read_volume_header(Path::new(path)) {
                    Ok((org, canary)) if org == self.drive.org && canary == self.drive.canary => {
                        json!({ "ok": true, "volume": "own" })
                    }
                    Ok(_) => json!({ "ok": false, "error": "foreign-volume" }),
                    Err(_) => json!({ "ok": false, "error": "no-canary" }),
                }
            }
            Some(other) => json!({ "ok": false, "error": "unsupported", "op": other }),
            None => json!({ "ok": false, "error": "malformed-request" }),
        }
    }

    /// Serve one connection until the peer closes it. A refused frame ends the connection and
    /// returns the reason. Nothing is replied to a refused frame.
    pub fn serve<S: Read + Write>(&mut self, stream: &mut S) -> Result<(), ChannelError> {
        loop {
            let frame = match self.reader.read(stream) {
                Ok(f) => f,
                Err(ChannelError::Closed) => return Ok(()),
                Err(e) => return Err(e),
            };
            let reply = serde_json::to_vec(&self.handle(&frame.body)).expect("json value");
            write_frame(
                stream,
                &self.drive.key,
                &self.drive.org,
                self.drive.generation,
                Direction::Reply,
                frame.counter,
                &reply,
            )?;
        }
    }
}

// ---------------------------------------------------------------------------
// Host channel
// ---------------------------------------------------------------------------

/// The host side of one connection to one org's guest.
pub struct GuestChannel {
    stream: UnixStream,
    key: ChannelKey,
    org: String,
    generation: u64,
    next: u64,
    reader: FrameReader,
}

impl GuestChannel {
    /// Connect to the org's own vsock socket and perform Firecracker's host-initiated handshake.
    /// The counter starts at the wall clock in microseconds, so a new host connection is above
    /// every counter an earlier one used. A clock that runs backwards is refused by the guest as
    /// a replay, which fails closed.
    pub fn connect(
        vsock: &Path,
        port: u32,
        drive: &ConfigDrive,
        deadline: Duration,
    ) -> Result<Self, ChannelError> {
        let mut stream = UnixStream::connect(vsock).map_err(io_error)?;
        stream.set_read_timeout(Some(deadline)).map_err(io_error)?;
        stream.set_write_timeout(Some(deadline)).map_err(io_error)?;
        stream
            .write_all(format!("CONNECT {port}\n").as_bytes())
            .map_err(io_error)?;
        let mut ack = Vec::new();
        let mut one = [0u8; 1];
        while ack.len() < 64 {
            stream.read_exact(&mut one).map_err(io_error)?;
            if one[0] == b'\n' {
                break;
            }
            ack.push(one[0]);
        }
        let ack = String::from_utf8_lossy(&ack).to_string();
        if !ack.starts_with("OK ") {
            return Err(ChannelError::HandshakeRefused(ack));
        }
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(1);
        Ok(Self {
            stream,
            key: drive.key.clone(),
            org: drive.org.clone(),
            generation: drive.generation,
            next: start.max(1),
            reader: FrameReader::new(
                drive.key.clone(),
                &drive.org,
                drive.generation,
                Direction::Reply,
            ),
        })
    }

    /// One authenticated request and its authenticated reply. The reply must echo the counter.
    pub fn call(&mut self, body: &Value) -> Result<Value, ChannelError> {
        let bytes = serde_json::to_vec(body).map_err(|e| ChannelError::Malformed(e.to_string()))?;
        let counter = self.next;
        self.next += 1;
        write_frame(
            &mut self.stream,
            &self.key,
            &self.org,
            self.generation,
            Direction::Request,
            counter,
            &bytes,
        )?;
        let reply = self.reader.read(&mut self.stream)?;
        if reply.counter != counter {
            return Err(ChannelError::Replay {
                counter: reply.counter,
                last: counter,
            });
        }
        serde_json::from_slice(&reply.body).map_err(|e| ChannelError::Malformed(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> ChannelKey {
        ChannelKey::from_bytes([b; KEY_BYTES])
    }

    fn frame(k: &ChannelKey, org: &str, generation: u64, counter: u64, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        write_frame(
            &mut v,
            k,
            org,
            generation,
            Direction::Request,
            counter,
            body,
        )
        .unwrap();
        v
    }

    #[test]
    fn a_frame_round_trips_and_every_tamper_is_refused() {
        let k = key(1);
        let good = frame(&k, "acme", 3, 7, b"hello");
        let mut r = FrameReader::new(k.clone(), "acme", 3, Direction::Request);
        let f = r.read(&mut &good[..]).unwrap();
        assert_eq!((f.counter, f.body.as_slice()), (7, &b"hello"[..]));

        // Flip each byte of the payload in turn: no flip may be accepted.
        for i in 4..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1;
            let mut r = FrameReader::new(k.clone(), "acme", 3, Direction::Request);
            assert!(r.read(&mut &bad[..]).is_err(), "byte {i} flip accepted");
        }
    }

    #[test]
    fn wrong_org_old_generation_replay_wrong_key_and_oversize_are_each_refused() {
        let k = key(2);
        let mut r = FrameReader::new(k.clone(), "acme", 2, Direction::Request);
        let org = frame(&k, "other", 2, 1, b"{}");
        assert!(matches!(
            r.read(&mut &org[..]),
            Err(ChannelError::WrongOrg { .. })
        ));
        let old = frame(&k, "acme", 1, 1, b"{}");
        assert!(matches!(
            r.read(&mut &old[..]),
            Err(ChannelError::WrongGeneration { frame: 1, own: 2 })
        ));
        let foreign_key = frame(&key(3), "acme", 2, 1, b"{}");
        assert!(matches!(
            r.read(&mut &foreign_key[..]),
            Err(ChannelError::BadTag)
        ));
        let ok = frame(&k, "acme", 2, 5, b"{}");
        r.read(&mut &ok[..]).unwrap();
        assert!(matches!(
            r.read(&mut &ok[..]),
            Err(ChannelError::Replay {
                counter: 5,
                last: 5
            })
        ));
        let lower = frame(&k, "acme", 2, 4, b"{}");
        assert!(matches!(
            r.read(&mut &lower[..]),
            Err(ChannelError::Replay { .. })
        ));
        // A reply is not accepted where a request is expected.
        let mut reply = Vec::new();
        write_frame(&mut reply, &k, "acme", 2, Direction::Reply, 9, b"{}").unwrap();
        assert!(matches!(
            r.read(&mut &reply[..]),
            Err(ChannelError::WrongDirection)
        ));
        // The size bound is enforced on write and on the announced length, before any read.
        assert!(matches!(
            write_frame(
                &mut Vec::new(),
                &k,
                "acme",
                2,
                Direction::Request,
                6,
                &vec![0u8; MAX_BODY_BYTES + 1]
            ),
            Err(ChannelError::TooLarge(_))
        ));
        let huge = (u32::MAX).to_be_bytes();
        assert!(matches!(
            r.read(&mut &huge[..]),
            Err(ChannelError::TooLarge(_))
        ));
        // A refused frame did not advance the replay state.
        assert_eq!(r.last_counter(), 5);
    }

    #[test]
    fn the_config_drive_round_trips_and_a_foreign_file_is_not_a_drive() {
        let d = ConfigDrive {
            org: "acme".into(),
            generation: 4,
            canary: "c0ffee".into(),
            key: key(9),
        };
        let bytes = d.encode();
        assert_eq!(bytes.len(), CONFIG_DRIVE_BYTES);
        let back = ConfigDrive::decode(&bytes).unwrap();
        assert_eq!((back.org.as_str(), back.generation), ("acme", 4));
        assert_eq!(back.key, d.key);
        assert!(ConfigDrive::decode(&vec![7u8; CONFIG_DRIVE_BYTES]).is_err());
        assert_eq!(format!("{:?}", d.key), "ChannelKey(<redacted>)");
    }

    #[test]
    fn the_agent_answers_a_closed_vocabulary_and_refuses_workloads() {
        let agent = GuestAgent::new(ConfigDrive {
            org: "acme".into(),
            generation: 1,
            canary: "c".into(),
            key: key(4),
        });
        assert_eq!(agent.handle(br#"{"op":"ping"}"#)["ok"], true);
        assert_eq!(agent.handle(br#"{"op":"identity"}"#)["org"], "acme");
        let r = agent.handle(br#"{"op":"run","argv":["sh"]}"#);
        assert_eq!(
            (r["ok"].clone(), r["error"].clone()),
            (false.into(), "unsupported".into())
        );
        assert_eq!(agent.handle(b"not json")["error"], "malformed-request");
    }
}
