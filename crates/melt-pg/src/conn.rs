//! One Postgres connection over TCP. Blocking I/O. Text format only.
//!
//! Values reach the server as bound parameters. There is no API that formats values into SQL.
//! `batch_execute` runs multi-statement SQL with no parameters and is for migrations and setup.

use crate::proto::{self, Message, Reader};
use crate::scram;
use crate::tls::{Stream, TlsConfig};
use melt_core::Redacted;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum PgError {
    Io(io::Error),
    Protocol(String),
    Auth(String),
    /// The server rejected a statement. `code` is the five character SQLSTATE.
    Server {
        code: String,
        severity: String,
        message: String,
    },
    Closed,
    /// TLS was asked for and could not be set up. Never downgraded to plain text.
    Tls(String),
}

impl fmt::Display for PgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PgError::Io(e) => write!(f, "io: {e}"),
            PgError::Protocol(m) => write!(f, "protocol: {m}"),
            PgError::Auth(m) => write!(f, "auth: {m}"),
            PgError::Server {
                code,
                severity,
                message,
            } => write!(f, "{severity} {code}: {message}"),
            PgError::Closed => write!(f, "connection closed"),
            PgError::Tls(m) => write!(f, "tls: {m}"),
        }
    }
}

impl std::error::Error for PgError {}

impl From<io::Error> for PgError {
    fn from(e: io::Error) -> Self {
        if matches!(e.kind(), io::ErrorKind::UnexpectedEof) {
            PgError::Closed
        } else {
            PgError::Io(e)
        }
    }
}

impl PgError {
    /// SQLSTATE if this is a server error.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            PgError::Server { code, .. } => Some(code),
            _ => None,
        }
    }
}

pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Redacted<String>,
    pub database: String,
    pub timeout: Option<Duration>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password)
            .field("database", &self.database)
            .finish()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// The command tag, such as `SELECT 3` or `INSERT 0 1`.
    pub tag: String,
}

impl Rows {
    /// Rows changed, from the command tag. None for commands that report no count.
    pub fn affected(&self) -> Option<u64> {
        self.tag.rsplit(' ').next()?.parse().ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub pid: i32,
    pub channel: String,
    pub payload: String,
}

pub struct Connection {
    stream: Stream,
    notifications: VecDeque<Notification>,
    broken: bool,
    tx_status: u8,
}

fn random_nonce() -> io::Result<String> {
    use std::io::Read;
    let mut raw = [0u8; 18];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(crate::base64::encode(&raw))
}

fn parse_error(body: &[u8]) -> PgError {
    let mut r = Reader::new(body);
    let (mut code, mut severity, mut message) = (String::new(), String::new(), String::new());
    while let Some(field) = r.u8() {
        if field == 0 {
            break;
        }
        let Some(v) = r.cstr() else { break };
        match field {
            b'C' => code = v.into(),
            b'S' => severity = v.into(),
            b'M' => message = v.into(),
            _ => {}
        }
    }
    PgError::Server {
        code,
        severity,
        message,
    }
}

fn no_nul(sql: &str) -> Result<(), PgError> {
    if sql.as_bytes().contains(&0) {
        Err(PgError::Protocol("statement contains a NUL byte".into()))
    } else {
        Ok(())
    }
}

impl Connection {
    pub fn connect(o: &ConnectOptions) -> Result<Connection, PgError> {
        Self::connect_with(o, None)
    }

    /// Connect over TLS. The server must offer it and its certificate must chain to the configured authority and match
    /// the name. There is no fallback to plain text.
    pub fn connect_tls(o: &ConnectOptions, tls: &TlsConfig) -> Result<Connection, PgError> {
        Self::connect_with(o, Some(tls))
    }

    fn connect_with(o: &ConnectOptions, tls: Option<&TlsConfig>) -> Result<Connection, PgError> {
        no_nul(&o.user)?;
        no_nul(&o.database)?;
        let mut sock = match o.timeout {
            Some(timeout) => {
                let deadline = Instant::now().checked_add(timeout);
                let mut last_error = None;
                let mut connected = None;
                for address in (o.host.as_str(), o.port).to_socket_addrs()? {
                    let remaining = deadline
                        .map(|end| end.saturating_duration_since(Instant::now()))
                        .unwrap_or(timeout);
                    if remaining.is_zero() {
                        return Err(PgError::Io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Postgres connect deadline expired",
                        )));
                    }
                    match TcpStream::connect_timeout(&address, remaining) {
                        Ok(socket) => {
                            connected = Some(socket);
                            break;
                        }
                        Err(error) => last_error = Some(error),
                    }
                }
                connected.ok_or_else(|| {
                    PgError::Io(last_error.unwrap_or_else(|| {
                        io::Error::new(io::ErrorKind::AddrNotAvailable, "no Postgres address")
                    }))
                })?
            }
            None => TcpStream::connect((o.host.as_str(), o.port))?,
        };
        sock.set_nodelay(true)?;
        sock.set_read_timeout(o.timeout)?;
        sock.set_write_timeout(o.timeout)?;
        let stream = match tls {
            None => Stream::Plain(sock),
            Some(cfg) => {
                use std::io::{Read, Write};
                // SSLRequest: length 8, then the magic code 80877103. The server answers one byte, S or N.
                let mut request = Vec::with_capacity(8);
                request.extend_from_slice(&8i32.to_be_bytes());
                request.extend_from_slice(&80_877_103i32.to_be_bytes());
                sock.write_all(&request)?;
                let mut answer = [0u8; 1];
                sock.read_exact(&mut answer)?;
                match answer[0] {
                    b'S' => {
                        Stream::wrap(sock, cfg, &o.host).map_err(|e| PgError::Tls(e.to_string()))?
                    }
                    b'N' => {
                        return Err(PgError::Tls(
                            "the server does not offer TLS, and plain text is not an option".into(),
                        ))
                    }
                    other => {
                        return Err(PgError::Protocol(format!(
                            "unexpected answer {other:#04x} to the TLS request"
                        )))
                    }
                }
            }
        };
        let mut c = Connection {
            stream,
            notifications: VecDeque::new(),
            broken: false,
            tx_status: b'I',
        };
        c.send(&proto::startup(&o.user, &o.database))?;
        c.authenticate(o.password.expose())?;
        c.until_ready()?;
        Ok(c)
    }

    fn send(&mut self, msg: &[u8]) -> Result<(), PgError> {
        let r = proto::write_all(&mut self.stream, msg).and_then(|()| self.stream.flush());
        r.map_err(|e| {
            self.broken = true;
            e.into()
        })
    }

    fn read(&mut self) -> Result<Message, PgError> {
        proto::read_message(&mut self.stream).map_err(|e| {
            self.broken = true;
            e.into()
        })
    }

    /// True after an I/O or framing failure. A broken connection must be dropped, not reused.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    pub(crate) fn idle_peer_closed(&self) -> bool {
        self.stream.peer_closed()
    }

    fn ready_status(&mut self, body: &[u8]) -> Result<(), PgError> {
        if body.len() != 1 || !matches!(body[0], b'I' | b'T' | b'E') {
            self.broken = true;
            return Err(PgError::Protocol("bad ReadyForQuery status".into()));
        }
        self.tx_status = body[0];
        Ok(())
    }

    pub(crate) fn ready_for_reuse(&mut self) -> bool {
        if self.broken {
            return false;
        }
        if self.tx_status != b'I' {
            if self.batch_execute("ROLLBACK").is_err() {
                return false;
            }
        }
        !self.broken && self.tx_status == b'I'
    }

    fn authenticate(&mut self, password: &str) -> Result<(), PgError> {
        let mut scram_client: Option<scram::Client> = None;
        let mut server_final_verified = false;
        loop {
            let m = self.read()?;
            match m.tag {
                b'E' => return Err(parse_error(&m.body)),
                b'R' => {
                    let mut r = Reader::new(&m.body);
                    match r
                        .i32()
                        .ok_or_else(|| PgError::Protocol("short auth message".into()))?
                    {
                        0 if server_final_verified => return Ok(()),
                        0 => {
                            return Err(PgError::Auth("SCRAM server proof was not verified".into()))
                        }
                        10 => {
                            let mut offered = Vec::new();
                            while let Some(name) = r.cstr() {
                                if name.is_empty() {
                                    break;
                                }
                                offered.push(name);
                            }
                            if !offered.contains(&"SCRAM-SHA-256") {
                                return Err(PgError::Auth("server offers no SCRAM-SHA-256".into()));
                            }
                            let nonce = random_nonce()?;
                            let client = scram::Client::new(&nonce);
                            self.send(&proto::sasl_initial(
                                "SCRAM-SHA-256",
                                client.first_message().as_bytes(),
                            ))?;
                            scram_client = Some(client);
                        }
                        11 => {
                            let c = scram_client.as_mut().ok_or_else(|| {
                                PgError::Protocol("unexpected SASL continue".into())
                            })?;
                            let server_first = std::str::from_utf8(r.remaining())
                                .map_err(|_| PgError::Protocol("bad SASL data".into()))?;
                            let fin = c
                                .final_message(password.as_bytes(), server_first)
                                .map_err(|e| PgError::Auth(format!("{e:?}")))?;
                            self.send(&proto::sasl_response(fin.as_bytes()))?;
                        }
                        12 => {
                            let c = scram_client
                                .as_ref()
                                .ok_or_else(|| PgError::Protocol("unexpected SASL final".into()))?;
                            let server_final = std::str::from_utf8(r.remaining())
                                .map_err(|_| PgError::Protocol("bad SASL data".into()))?;
                            c.verify_server(server_final)
                                .map_err(|e| PgError::Auth(format!("{e:?}")))?;
                            server_final_verified = true;
                        }
                        3 | 5 => {
                            return Err(PgError::Auth(
                                "server requested a weaker method than SCRAM-SHA-256".into(),
                            ))
                        }
                        other => {
                            return Err(PgError::Auth(format!("unsupported auth method {other}")))
                        }
                    }
                }
                other => {
                    return Err(PgError::Protocol(format!(
                        "unexpected message {:?} during auth",
                        other as char
                    )))
                }
            }
        }
    }

    fn until_ready(&mut self) -> Result<(), PgError> {
        loop {
            let m = self.read()?;
            match m.tag {
                b'Z' => {
                    self.ready_status(&m.body)?;
                    return Ok(());
                }
                b'E' => return Err(parse_error(&m.body)),
                b'A' => self.stash_notification(&m.body),
                _ => {}
            }
        }
    }

    fn stash_notification(&mut self, body: &[u8]) {
        let mut r = Reader::new(body);
        if let (Some(pid), Some(channel), Some(payload)) = (r.i32(), r.cstr(), r.cstr()) {
            self.notifications.push_back(Notification {
                pid,
                channel: channel.into(),
                payload: payload.into(),
            });
        }
    }

    /// Run one statement with bound parameters. `$1`, `$2`, ... in `sql` take `params` in order.
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        no_nul(sql)?;
        if params.len() > i16::MAX as usize {
            return Err(PgError::Protocol("too many parameters".into()));
        }
        self.send(&proto::extended(sql, params))?;
        self.collect(false)
    }

    /// Run SQL with no parameters. It may hold several statements. Returns the last result.
    pub fn batch_execute(&mut self, sql: &str) -> Result<Rows, PgError> {
        no_nul(sql)?;
        self.send(&proto::query(sql))?;
        let result = self.collect(true)?;
        if sql.trim().eq_ignore_ascii_case("commit") && result.tag == "ROLLBACK" {
            return Err(PgError::Protocol(
                "the transaction was rolled back instead of committed".into(),
            ));
        }
        Ok(result)
    }

    /// Read until ReadyForQuery. After an error the stream is drained so the connection stays usable.
    fn collect(&mut self, keep_last: bool) -> Result<Rows, PgError> {
        let mut rows = Rows::default();
        let mut failure: Option<PgError> = None;
        loop {
            let m = self.read()?;
            match m.tag {
                b'Z' => {
                    self.ready_status(&m.body)?;
                    return failure.map_or(Ok(rows), Err);
                }
                b'E' if failure.is_none() => failure = Some(parse_error(&m.body)),
                b'A' => self.stash_notification(&m.body),
                b'T' => {
                    if keep_last {
                        rows = Rows::default();
                    }
                    rows.columns = parse_columns(&m.body).map_err(|e| {
                        self.broken = true;
                        e
                    })?;
                }
                b'D' => rows.rows.push(parse_row(&m.body).map_err(|e| {
                    self.broken = true;
                    e
                })?),
                b'C' => {
                    if keep_last && !rows.tag.is_empty() {
                        rows = Rows::default();
                    }
                    let mut r = Reader::new(&m.body);
                    rows.tag = r.cstr().unwrap_or("").to_string();
                }
                b'G' | b'H' | b'W' => {
                    self.broken = true;
                    return Err(PgError::Protocol(
                        "COPY is not supported by this client".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    /// Notifications received so far. Drains the queue.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        self.notifications.drain(..).collect()
    }

    /// Block up to `wait` for one notification. Returns None on timeout.
    pub fn wait_notification(&mut self, wait: Duration) -> Result<Option<Notification>, PgError> {
        if let Some(n) = self.notifications.pop_front() {
            return Ok(Some(n));
        }
        let old = self.stream.read_timeout()?;
        let deadline = Instant::now()
            .checked_add(wait)
            .unwrap_or_else(Instant::now);
        let result = loop {
            let mut tag = [0u8; 1];
            match read_until(&mut self.stream, &mut tag, deadline) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break Ok(None)
                }
                Err(e) => {
                    self.broken = true;
                    break Err(e.into());
                }
                Ok(()) => {}
            }
            let message = (|| -> io::Result<Message> {
                let mut length = [0u8; 4];
                read_until(&mut self.stream, &mut length, deadline)?;
                let len = i32::from_be_bytes(length);
                if len < 4 || len as usize - 4 > proto::MAX_MESSAGE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "bad message length",
                    ));
                }
                let mut body = vec![0u8; len as usize - 4];
                read_until(&mut self.stream, &mut body, deadline)?;
                Ok(Message { tag: tag[0], body })
            })();
            match message {
                Ok(m) if m.tag == b'A' => {
                    self.stash_notification(&m.body);
                    break Ok(self.notifications.pop_front());
                }
                Ok(_) => continue,
                Err(e) => {
                    self.broken = true;
                    break Err(e.into());
                }
            }
        };
        if let Err(e) = self.stream.set_read_timeout(old) {
            self.broken = true;
            return Err(e.into());
        }
        result
    }
}

fn read_until(stream: &mut Stream, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "notification wait expired",
            ));
        }
        stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed",
                ))
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stream.write_all(&proto::terminate());
    }
}

fn parse_columns(body: &[u8]) -> Result<Vec<String>, PgError> {
    let bad = || PgError::Protocol("bad RowDescription".into());
    let mut r = Reader::new(body);
    let n = r.i16().ok_or_else(bad)?;
    let mut cols = Vec::with_capacity(n.max(0) as usize);
    for _ in 0..n {
        cols.push(r.cstr().ok_or_else(bad)?.to_string());
        r.take(18).ok_or_else(bad)?;
    }
    Ok(cols)
}

fn parse_row(body: &[u8]) -> Result<Vec<Option<String>>, PgError> {
    let bad = || PgError::Protocol("bad DataRow".into());
    let mut r = Reader::new(body);
    let n = r.i16().ok_or_else(bad)?;
    let mut row = Vec::with_capacity(n.max(0) as usize);
    for _ in 0..n {
        let len = r.i32().ok_or_else(bad)?;
        if len < 0 {
            row.push(None);
        } else {
            let raw = r.take(len as usize).ok_or_else(bad)?;
            row.push(Some(String::from_utf8(raw.to_vec()).map_err(|_| bad())?));
        }
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn fake_connection() -> (Connection, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (
            Connection {
                stream: Stream::Plain(client),
                notifications: VecDeque::new(),
                broken: false,
                tx_status: b'I',
            },
            server,
        )
    }

    #[test]
    fn connect_respects_zero_deadline() {
        let options = ConnectOptions {
            host: "127.0.0.1".into(),
            port: 5432,
            user: "postgres".into(),
            password: Redacted::new(String::new()),
            database: "postgres".into(),
            timeout: Some(Duration::ZERO),
        };
        assert!(matches!(
            Connection::connect(&options),
            Err(PgError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn notification_timeout_before_a_frame_keeps_connection_usable() {
        let (mut client, _server) = fake_connection();
        assert!(client
            .wait_notification(Duration::from_millis(20))
            .unwrap()
            .is_none());
        assert!(!client.is_broken());
    }

    #[test]
    fn notification_timeout_mid_frame_breaks_connection() {
        let (mut client, mut server) = fake_connection();
        server.write_all(&[b'A', 0, 0]).unwrap();
        assert!(matches!(
            client.wait_notification(Duration::from_millis(20)),
            Err(PgError::Io(_))
        ));
        assert!(client.is_broken());
    }

    #[test]
    fn authentication_ok_without_scram_proof_is_refused() {
        let (mut client, mut server) = fake_connection();
        server
            .write_all(&proto::Builder::new(b'R').i32(0).finish())
            .unwrap();
        assert!(matches!(
            client.authenticate("password"),
            Err(PgError::Auth(_))
        ));
    }

    #[test]
    fn malformed_rows_and_copy_poison_the_connection() {
        for tag in [b'T', b'D', b'G'] {
            let (mut client, mut server) = fake_connection();
            server
                .write_all(&proto::Builder::new(tag).finish())
                .unwrap();
            assert!(client.collect(false).is_err());
            assert!(client.is_broken(), "{tag}");
        }
    }

    #[test]
    fn batch_execute_returns_only_the_last_statement_result() {
        let (mut client, mut server) = fake_connection();
        for message in [
            proto::Builder::new(b'T')
                .i16(1)
                .cstr("n")
                .bytes(&[0; 18])
                .finish(),
            proto::Builder::new(b'D').i16(1).i32(1).bytes(b"1").finish(),
            proto::Builder::new(b'C').cstr("SELECT 1").finish(),
            proto::Builder::new(b'C').cstr("INSERT 0 1").finish(),
            proto::Builder::new(b'Z').byte(b'I').finish(),
        ] {
            server.write_all(&message).unwrap();
        }
        let result = client.collect(true).unwrap();
        assert_eq!(result.tag, "INSERT 0 1");
        assert!(result.columns.is_empty() && result.rows.is_empty());
    }

    #[test]
    fn error_fields_parse() {
        let body = b"SERROR\0C42P01\0Mrelation \"x\" does not exist\0\0";
        match parse_error(body) {
            PgError::Server {
                code,
                severity,
                message,
            } => {
                assert_eq!(code, "42P01");
                assert_eq!(severity, "ERROR");
                assert!(message.contains("does not exist"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rows_and_columns_parse() {
        let mut d = vec![0, 2];
        d.extend(2i32.to_be_bytes());
        d.extend(b"hi");
        d.extend((-1i32).to_be_bytes());
        assert_eq!(parse_row(&d).unwrap(), vec![Some("hi".to_string()), None]);
        assert!(parse_row(&d[..5]).is_err());

        let mut t = vec![0, 1];
        t.extend(b"id\0");
        t.extend([0u8; 18]);
        assert_eq!(parse_columns(&t).unwrap(), vec!["id".to_string()]);
    }

    #[test]
    fn affected_reads_the_tag() {
        let r = Rows {
            tag: "INSERT 0 3".into(),
            ..Rows::default()
        };
        assert_eq!(r.affected(), Some(3));
        assert_eq!(
            Rows {
                tag: "BEGIN".into(),
                ..Rows::default()
            }
            .affected(),
            None
        );
    }

    #[test]
    fn options_debug_hides_password() {
        let o = ConnectOptions {
            host: "h".into(),
            port: 1,
            user: "u".into(),
            password: Redacted::new("hunter2".into()),
            database: "d".into(),
            timeout: None,
        };
        assert!(!format!("{o:?}").contains("hunter2"));
    }

    #[test]
    fn nul_in_sql_is_an_error_not_a_panic() {
        assert!(no_nul("select\0 1").is_err());
        assert!(no_nul("select 1").is_ok());
    }
}
