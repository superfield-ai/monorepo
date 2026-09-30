//! The IMAP source adapter (blueprint IMAP-P-001 to P-007, IMAP-D-001, D-003, D-008, D-009, D-010).
//!
//! It maps the ETL `Source` trait onto a small, blocking IMAP client:
//!
//! - Identity is the mailbox UIDVALIDITY. A change is an epoch change (IMAP-P-002).
//! - The cursor is a UID. Only `UID SEARCH` and `UID FETCH` are ever sent, never a sequence number (IMAP-C-001).
//! - The mailbox is opened with `EXAMINE`, which is read-only, and messages are fetched with `BODY.PEEK[]`, so the
//!   adapter cannot change any flag (IMAP-P-005).
//! - Enumeration is bounded by the batch size and by UIDNEXT, never `n:*` (IMAP-D-008).
//! - A message lands as raw bytes and is never parsed, so a malformed message lands like any other (IMAP-C-004).
//! - The Message-ID is never read (IMAP-C-008).
//! - Any I/O failure drops the connection and fails the batch. The next call reconnects and re-examines (IMAP-D-009).
//!
//! Only plain connections to a loopback address are built. TLS arrives with `rustls`, and until then a non-loopback
//! host is refused rather than sending a password in the clear. IDLE is a later latency optimisation. Polling is
//! already the authoritative path (IMAP-P-006).

use crate::source::{Cursor, Fetched, Item, Source, SourceError};
use melt_core::Redacted;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_LINE: usize = 64 * 1024;
const MAX_UNTAGGED: usize = 100_000;
/// The widest a search window may grow, and the largest UIDNEXT accepted.
// A dense SEARCH response must fit inside MAX_LINE even at ten digit UIDs.
const MAX_WINDOW_WIDTH: u64 = 4_096;
const MAX_UIDNEXT: u64 = 1 << 32;

pub struct ImapConfig {
    /// A label for the account, used in the stream key. Not the login name.
    pub account: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Redacted<String>,
    pub mailbox: String,
    pub timeout: Duration,
    /// Largest message accepted. A bigger one is reported as a bad item and skipped over without being read into memory.
    pub max_message_bytes: usize,
}

impl ImapConfig {
    /// Refuses what this build cannot do safely.
    pub fn check(&self) -> Result<(), String> {
        let loopback = self.host == "localhost"
            || self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !loopback {
            return Err(format!(
                "host {:?} is not a loopback address, and TLS is not built yet, so a password would cross the network in the clear",
                self.host
            ));
        }
        for (what, v) in [
            ("user", &self.user),
            ("password", self.password.expose()),
            ("mailbox", &self.mailbox),
        ] {
            if v.is_empty()
                || v.bytes()
                    .any(|b| b == b'\r' || b == b'\n' || b == 0 || b >= 0x80)
            {
                return Err(format!(
                    "{what} must be non-empty printable ASCII, so it cannot break out of the command line"
                ));
            }
        }
        if self.max_message_bytes == 0 || self.timeout.is_zero() {
            return Err("max_message_bytes and timeout must be more than zero".into());
        }
        Ok(())
    }
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[derive(Debug)]
enum ImapError {
    Io(String),
    /// The server said NO or BAD, or sent something this client cannot follow.
    Protocol(String),
}

impl From<std::io::Error> for ImapError {
    fn from(e: std::io::Error) -> Self {
        ImapError::Io(e.to_string())
    }
}

impl From<ImapError> for SourceError {
    fn from(e: ImapError) -> Self {
        match e {
            ImapError::Io(m) => SourceError::Unavailable(m),
            ImapError::Protocol(m) => SourceError::Unavailable(format!("protocol: {m}")),
        }
    }
}

/// One `* ...` response. Literal payloads are held apart from the text, so message bytes are never parsed as protocol.
#[derive(Debug, Default)]
struct Untagged {
    text: String,
    literals: Vec<Vec<u8>>,
    /// A literal larger than the limit, drained and dropped.
    oversize: Option<usize>,
}

struct Session {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    tag: u32,
    max_message: usize,
    log: Arc<Mutex<Vec<String>>>,
    uidvalidity: u64,
    uidnext: u64,
}

impl Session {
    fn read_line(&mut self) -> Result<Vec<u8>, ImapError> {
        let mut line = Vec::new();
        loop {
            let chunk = self.reader.fill_buf()?;
            if chunk.is_empty() {
                return Err(ImapError::Io("the server closed the connection".into()));
            }
            match chunk.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    line.extend_from_slice(&chunk[..i]);
                    self.reader.consume(i + 1);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(line);
                }
                None => {
                    let n = chunk.len();
                    line.extend_from_slice(chunk);
                    self.reader.consume(n);
                }
            }
            if line.len() > MAX_LINE {
                return Err(ImapError::Protocol(
                    "a response line is longer than 64 KiB".into(),
                ));
            }
        }
    }

    /// Read one untagged response starting from its first line, following any literals.
    fn read_untagged(&mut self, first: Vec<u8>) -> Result<Untagged, ImapError> {
        let mut out = Untagged::default();
        let is_fetch = String::from_utf8_lossy(&first)
            .to_ascii_uppercase()
            .contains(" FETCH ");
        let mut line = first;
        loop {
            let text = String::from_utf8_lossy(&line).into_owned();
            let literal = is_fetch
                .then_some(text.as_str())
                .and_then(|text| text.strip_suffix('}'))
                .and_then(|t| {
                    let open = t.rfind('{')?;
                    let digits = t[open + 1..].trim_end_matches('+');
                    Some((open, digits.parse::<usize>().ok()?))
                });
            match literal {
                Some((open, n)) => {
                    out.text.push_str(&text[..open]);
                    out.text.push('\u{0}');
                    if n > self.max_message {
                        std::io::copy(
                            &mut (&mut self.reader).take(n as u64),
                            &mut std::io::sink(),
                        )?;
                        out.oversize = Some(n);
                        out.literals.push(Vec::new());
                    } else {
                        let mut buf = vec![0u8; n];
                        self.reader.read_exact(&mut buf)?;
                        out.literals.push(buf);
                    }
                    line = self.read_line()?;
                }
                None => {
                    out.text.push_str(&text);
                    return Ok(out);
                }
            }
        }
    }

    /// Send one command and collect its untagged responses. `Err(Protocol)` if the server answers NO or BAD.
    fn command(&mut self, cmd: &str, log_as: Option<&str>) -> Result<Vec<Untagged>, ImapError> {
        if cmd.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(ImapError::Protocol(
                "a command may not hold a line break".into(),
            ));
        }
        self.tag += 1;
        let tag = format!("m{}", self.tag);
        let mut log = self.log.lock().unwrap_or_else(|p| p.into_inner());
        if log.len() == 256 {
            log.remove(0);
        }
        log.push(log_as.unwrap_or(cmd).to_string());
        drop(log);
        self.writer
            .write_all(format!("{tag} {cmd}\r\n").as_bytes())?;
        let mut untagged = Vec::new();
        loop {
            let line = self.read_line()?;
            if let Some(rest) = line
                .strip_prefix(tag.as_bytes())
                .and_then(|r| r.strip_prefix(b" "))
            {
                let rest = String::from_utf8_lossy(rest).into_owned();
                return if rest.starts_with("OK") {
                    Ok(untagged)
                } else {
                    // Server text can hold anything, so it is trimmed and never includes the command.
                    Err(ImapError::Protocol(rest.chars().take(200).collect()))
                };
            }
            if line.starts_with(b"* ") {
                if untagged.len() >= MAX_UNTAGGED {
                    return Err(ImapError::Protocol("too many untagged responses".into()));
                }
                untagged.push(self.read_untagged(line)?);
            }
            // Anything else (a continuation request, a stray line) is ignored. The tag decides when we are done.
        }
    }

    fn connect(cfg: &ImapConfig, log: Arc<Mutex<Vec<String>>>) -> Result<Session, ImapError> {
        let addrs: Vec<_> = (cfg.host.as_str(), cfg.port).to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(ImapError::Io("the host has no address".into()));
        }
        if addrs.iter().any(|addr| !addr.ip().is_loopback()) {
            return Err(ImapError::Protocol(
                "the resolved address is not loopback".into(),
            ));
        }
        let mut last_error = None;
        let mut stream = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, cfg.timeout) {
                Ok(connected) => {
                    stream = Some(connected);
                    break;
                }
                Err(e) => last_error = Some(e),
            }
        }
        let stream = stream.ok_or_else(|| {
            ImapError::Io(
                last_error
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no loopback address connected".into()),
            )
        })?;
        stream.set_read_timeout(Some(cfg.timeout))?;
        stream.set_write_timeout(Some(cfg.timeout))?;
        let mut s = Session {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            tag: 0,
            max_message: cfg.max_message_bytes,
            log,
            uidvalidity: 0,
            uidnext: 0,
        };
        let greeting = s.read_line()?;
        if greeting.starts_with(b"* PREAUTH") {
            return Err(ImapError::Protocol(
                "the server's PREAUTH greeting is unsupported".into(),
            ));
        }
        if !greeting.starts_with(b"* OK") {
            return Err(ImapError::Protocol(
                "the server did not greet with OK".into(),
            ));
        }
        let caps = s.command("CAPABILITY", None)?;
        if caps
            .iter()
            .any(|u| u.text.to_ascii_uppercase().contains("LOGINDISABLED"))
        {
            return Err(ImapError::Protocol(
                "the server disables LOGIN and this build cannot use another method".into(),
            ));
        }
        let login = format!(
            "LOGIN {} {}",
            quote(&cfg.user),
            quote(cfg.password.expose())
        );
        s.command(&login, Some("LOGIN [redacted] [redacted]"))?;
        s.examine(&cfg.mailbox)?;
        Ok(s)
    }

    /// Open the mailbox read-only and read its epoch and next UID.
    fn examine(&mut self, mailbox: &str) -> Result<(), ImapError> {
        let responses = self.command(&format!("EXAMINE {}", quote(mailbox)), None)?;
        let (mut validity, mut next) = (None, None);
        for r in &responses {
            validity = validity.or_else(|| number_after(&r.text, "[UIDVALIDITY "));
            next = next.or_else(|| number_after(&r.text, "[UIDNEXT "));
        }
        self.uidvalidity =
            validity.ok_or_else(|| ImapError::Protocol("the server sent no UIDVALIDITY".into()))?;
        let next = next.ok_or_else(|| ImapError::Protocol("the server sent no UIDNEXT".into()))?;
        // UIDs are 32 bit (RFC 3501). A bigger UIDNEXT is a broken or hostile server, and would let it make us search forever.
        if next > MAX_UIDNEXT {
            return Err(ImapError::Protocol(
                "UIDNEXT is beyond the 32 bit UID range".into(),
            ));
        }
        self.uidnext = next;
        Ok(())
    }

    fn uid_search(&mut self, lo: u64, hi: u64) -> Result<Vec<u64>, ImapError> {
        let responses = self.command(&format!("UID SEARCH UID {lo}:{hi}"), None)?;
        let mut uids = Vec::new();
        for r in responses {
            if let Some(list) = r.text.strip_prefix("* SEARCH") {
                for w in list.split_whitespace() {
                    let uid: u64 = w.parse().map_err(|_| {
                        ImapError::Protocol("a SEARCH result is not a number".into())
                    })?;
                    // A server that returns UIDs outside the range asked for is broken. Trusting it could move the cursor wrongly.
                    if uid < lo || uid > hi {
                        return Err(ImapError::Protocol(
                            "SEARCH returned a UID outside the range asked for".into(),
                        ));
                    }
                    uids.push(uid);
                }
            }
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    /// Up to `limit` UIDs after `after`, ascending, found in bounded windows below UIDNEXT. A window starts as wide as
    /// the batch and doubles each time one comes back empty, so a mailbox with a long run of expunged UIDs is crossed
    /// in a few requests. It never stops at a gap: an empty answer means nothing is left below UIDNEXT.
    fn uids_after(&mut self, after: u64, limit: usize) -> Result<Vec<u64>, ImapError> {
        let top = self.uidnext.saturating_sub(1);
        let mut lo = after.saturating_add(1);
        let mut width = (limit as u64).clamp(1, MAX_WINDOW_WIDTH);
        let mut found = Vec::new();
        // Each window that finds something moves toward `limit`, and each empty one doubles the width, so this ends
        // in at most `limit` plus about twenty-four rounds, however sparse the mailbox is.
        loop {
            if lo > top || found.len() >= limit {
                return Ok(truncated(found, limit));
            }
            let hi = top.min(lo.saturating_add(width).saturating_sub(1));
            let hits = self.uid_search(lo, hi)?;
            if hits.is_empty() {
                width = width.saturating_mul(2).min(MAX_WINDOW_WIDTH);
            }
            found.extend(hits);
            lo = hi + 1;
        }
    }

    /// The raw bytes of one message, `Ok(None)` if the server has none for that UID (expunged since the search).
    fn fetch(&mut self, uid: u64) -> Result<Option<Untagged>, ImapError> {
        let responses = self.command(&format!("UID FETCH {uid} (BODY.PEEK[])"), None)?;
        let mut saw_uid = false;
        for r in responses {
            if r.text.contains("FETCH") && number_after(&r.text, "UID ") == Some(uid) {
                saw_uid = true;
                if r.text.contains("BODY[]") {
                    return Ok(Some(r));
                }
            }
        }
        if saw_uid {
            Err(ImapError::Protocol(
                "FETCH omitted the requested body".into(),
            ))
        } else {
            Ok(None)
        }
    }
}

fn fetch_body(response: Untagged, max_message: usize) -> Result<Vec<u8>, ImapError> {
    if let Some(bytes) = response.literals.into_iter().next() {
        return Ok(bytes);
    }
    let tail = response
        .text
        .split_once("BODY[]")
        .ok_or_else(|| ImapError::Protocol("FETCH omitted BODY[]".into()))?
        .1
        .trim_start();
    if tail.starts_with("NIL") {
        return Err(ImapError::Protocol(
            "FETCH returned NIL for the requested body".into(),
        ));
    }
    let bytes = tail.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Err(ImapError::Protocol(
            "FETCH body is not an IMAP nstring".into(),
        ));
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Ok(out),
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                out.push(bytes[i]);
            }
            byte => out.push(byte),
        }
        if out.len() > max_message {
            return Err(ImapError::Protocol(
                "quoted FETCH body exceeds the configured limit".into(),
            ));
        }
        i += 1;
    }
    Err(ImapError::Protocol("unterminated quoted FETCH body".into()))
}

fn truncated(mut v: Vec<u64>, limit: usize) -> Vec<u64> {
    v.truncate(limit);
    v
}

/// The unsigned number right after `marker` in `text`.
fn number_after(text: &str, marker: &str) -> Option<u64> {
    let at = text.find(marker)? + marker.len();
    let digits: String = text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

pub struct ImapSource {
    cfg: ImapConfig,
    session: Option<Session>,
    identity: Option<String>,
    log: Arc<Mutex<Vec<String>>>,
}

impl ImapSource {
    pub fn new(cfg: ImapConfig) -> Result<ImapSource, String> {
        cfg.check()?;
        Ok(ImapSource {
            cfg,
            session: None,
            identity: None,
            log: Arc::default(),
        })
    }

    /// Every command sent so far, with the login redacted. For the tests that prove only UID commands are used.
    pub fn command_log(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// A session that has just examined the mailbox. A live session re-examines. A dead one reconnects.
    fn ready(&mut self) -> Result<&mut Session, SourceError> {
        let mailbox = self.cfg.mailbox.clone();
        let reuse = match self.session.as_mut() {
            Some(s) => s.examine(&mailbox).is_ok(),
            None => false,
        };
        if !reuse {
            self.session = None;
            self.session = Some(Session::connect(&self.cfg, self.log.clone())?);
        }
        Ok(self.session.as_mut().expect("just set"))
    }

    fn drop_on_error<T>(&mut self, r: Result<T, ImapError>) -> Result<T, SourceError> {
        if r.is_err() {
            self.session = None;
        }
        r.map_err(SourceError::from)
    }
}

impl Source for ImapSource {
    fn key(&self) -> String {
        format!(
            "imap:{}:{}",
            crate::runner::escape_component(&self.cfg.account),
            crate::runner::escape_component(&self.cfg.mailbox)
        )
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        // A new connection each time, so the epoch is read fresh at the start of a run.
        self.session = None;
        let s = self.ready()?;
        let id = s.uidvalidity.to_string();
        self.identity = Some(id.clone());
        Ok(id)
    }

    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        let validity = {
            let s = self.ready()?;
            s.uidvalidity.to_string()
        };
        if self
            .identity
            .as_deref()
            .is_some_and(|known| known != validity)
        {
            return Err(SourceError::Contract(format!(
                "UIDVALIDITY changed from {} to {validity} during the run",
                self.identity.clone().unwrap_or_default()
            )));
        }
        let uid_epoch = validity;
        let after_uid = u64::try_from(after.position).unwrap_or(0);
        let work = (|| -> Result<Vec<Fetched>, ImapError> {
            let s = self.session.as_mut().expect("ready() set the session");
            let uids = s.uids_after(after_uid, limit)?;
            let mut out = Vec::new();
            for uid in uids {
                let id = format!("{uid_epoch}:{uid}");
                let cursor = Cursor::new(uid as i64, 0);
                match s.fetch(uid)? {
                    // Gone since the search: nothing to land, and the next search will not list it.
                    None => {}
                    Some(r) if r.oversize.is_some() => out.push(Fetched::Bad {
                        id,
                        cursor,
                        reason: format!(
                            "the message is {} bytes, over the limit",
                            r.oversize.unwrap_or(0)
                        ),
                        raw: None,
                    }),
                    Some(r) => {
                        let payload = fetch_body(r, s.max_message)?;
                        out.push(Fetched::Ok(Item {
                            id,
                            cursor,
                            payload,
                        }));
                    }
                }
            }
            Ok(out)
        })();
        self.drop_on_error(work)
    }

    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError> {
        let validity = self.ready()?.uidvalidity.to_string();
        let after_uid = u64::try_from(after.position).unwrap_or(0);
        let work = (|| -> Result<Vec<(String, Cursor)>, ImapError> {
            let s = self.session.as_mut().expect("ready() set the session");
            Ok(s.uids_after(after_uid, limit)?
                .into_iter()
                .map(|uid| (format!("{validity}:{uid}"), Cursor::new(uid as i64, 0)))
                .collect())
        })();
        self.drop_on_error(work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_nstrings_keep_quoted_bytes_and_refuse_nil() {
        let quoted = Untagged {
            text: "* 1 FETCH (UID 9 BODY[] \"a\\\"b\\\\c\")".into(),
            ..Untagged::default()
        };
        assert_eq!(fetch_body(quoted, 100).unwrap(), b"a\"b\\c");
        let nil = Untagged {
            text: "* 1 FETCH (UID 9 BODY[] NIL)".into(),
            ..Untagged::default()
        };
        assert!(fetch_body(nil, 100).is_err());
    }

    fn cfg() -> ImapConfig {
        ImapConfig {
            account: "acct".into(),
            host: "127.0.0.1".into(),
            port: 1,
            user: "u".into(),
            password: Redacted::new("p".into()),
            mailbox: "INBOX".into(),
            timeout: Duration::from_secs(5),
            max_message_bytes: 1 << 20,
        }
    }

    #[test]
    fn only_loopback_hosts_are_accepted_until_tls_exists() {
        for ok in ["127.0.0.1", "127.9.9.9", "::1", "localhost"] {
            let mut c = cfg();
            c.host = ok.into();
            assert_eq!(c.check(), Ok(()), "{ok}");
        }
        for bad in [
            "mail.example.com",
            "10.0.0.5",
            "8.8.8.8",
            "",
            "127.0.0.1.evil.com",
        ] {
            let mut c = cfg();
            c.host = bad.into();
            assert!(c.check().unwrap_err().contains("TLS"), "{bad}");
        }
    }

    #[test]
    fn credentials_and_mailbox_cannot_carry_line_breaks_or_be_empty() {
        for (label, edit) in [
            (
                "user newline",
                (|c: &mut ImapConfig| c.user = "a\r\nb".into()) as fn(&mut ImapConfig),
            ),
            ("user empty", |c| c.user.clear()),
            ("password newline", |c| {
                c.password = Redacted::new("x\ny".into())
            }),
            ("password nul", |c| {
                c.password = Redacted::new("x\0y".into())
            }),
            ("mailbox newline", |c| {
                c.mailbox = "INBOX\r\nA1 LOGOUT".into()
            }),
            ("mailbox non-ascii", |c| c.mailbox = "Entwürfe".into()),
            ("zero limit", |c| c.max_message_bytes = 0),
            ("zero timeout", |c| c.timeout = Duration::ZERO),
        ] {
            let mut c = cfg();
            edit(&mut c);
            assert!(c.check().is_err(), "{label}");
        }
    }

    #[test]
    fn quoting_escapes_quotes_and_backslashes() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote("a\\b"), "\"a\\\\b\"");
        assert_eq!(quote("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn numbers_are_read_after_their_marker() {
        assert_eq!(
            number_after("* OK [UIDVALIDITY 3857529045] ok", "[UIDVALIDITY "),
            Some(3857529045)
        );
        assert_eq!(number_after("* OK [UIDNEXT 4392]", "[UIDNEXT "), Some(4392));
        assert_eq!(
            number_after("* 1 FETCH (UID 77 BODY[] \0)", "UID "),
            Some(77)
        );
        assert_eq!(number_after("* OK", "[UIDNEXT "), None);
        assert_eq!(number_after("[UIDNEXT x]", "[UIDNEXT "), None);
    }

    #[test]
    fn a_failed_connection_is_unavailable_not_a_panic() {
        let mut s = ImapSource::new(cfg()).unwrap();
        assert!(matches!(s.identity(), Err(SourceError::Unavailable(_))));
        assert!(matches!(
            s.fetch_after(Cursor::START, 10),
            Err(SourceError::Unavailable(_))
        ));
        assert_eq!(s.key(), "imap:acct:INBOX");
        let mut first = cfg();
        first.account = "a:b".into();
        first.mailbox = "c".into();
        let mut second = cfg();
        second.account = "a".into();
        second.mailbox = "b:c".into();
        assert_ne!(
            ImapSource::new(first).unwrap().key(),
            ImapSource::new(second).unwrap().key()
        );
    }
}
