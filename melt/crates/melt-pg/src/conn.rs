//! One Postgres connection over TCP, or over a local Unix socket when the host is an absolute path. Blocking I/O. Text
//! format only.
//!
//! A host that starts with `/` is a socket directory, as libpq reads `host=<dir> port=<n>`: the socket is
//! `<dir>/.s.PGSQL.<n>`. The CCSD Postgres broker serves its workload there (ccsd ADR 0013). With no password, the
//! connection expects the endpoint to authenticate it without one, which is what the broker does. With a password, a
//! local socket runs the same SCRAM exchange as TCP.
//!
//! The bytes on the wire come from `postgres-protocol`, a bought codec. It encodes every frontend message, parses every
//! backend message, and runs the SCRAM-SHA-256 exchange with SASLprep. This file only orders those messages: startup,
//! authentication, one extended query, and reading until the server is ready again.
//!
//! Values reach the server as bound parameters. There is no API that formats values into SQL.
//! `batch_execute` runs multi-statement SQL with no parameters and is for migrations and setup.

use crate::tls::{Stream, TlsConfig};
use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use melt_core::Redacted;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::{
    DataRowBody, ErrorResponseBody, Header, Message, NotificationResponseBody, RowDescriptionBody,
};
use postgres_protocol::message::frontend;
use postgres_protocol::IsNull;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Refuse backend messages larger than this. Guards against a hostile or corrupt length.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;
/// How much one socket read asks for. A TLS record holds at most 16 KiB.
const READ_CHUNK: usize = 16 * 1024;
/// The shortest and longest pause while a pipeline can neither write nor read.
const PUMP_NAP: (Duration, Duration) = (Duration::from_micros(20), Duration::from_millis(1));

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
    /// How long a socket read or write may wait. `None` waits forever.
    pub timeout: Option<Duration>,
    /// The session's server-side `statement_timeout`, sent in the startup message. A statement that runs longer fails
    /// with SQLSTATE 57014 (`query_canceled`) and the connection stays usable. Keep it below `timeout`, so a slow
    /// statement ends with that named error and not with the client's bare `EAGAIN`. `None` keeps the server's default.
    /// It is rounded down to whole milliseconds, and at least one.
    pub statement_timeout: Option<Duration>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password)
            .field("database", &self.database)
            .field("timeout", &self.timeout)
            .field("statement_timeout", &self.statement_timeout)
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

/// The connection inside [`Connection::transaction`]. The guard owns BEGIN, COMMIT and ROLLBACK. A closure that ends the
/// transaction itself makes the call an error.
///
/// It is also the rollback guard. Dropping it without a commit rolls the transaction back. That covers an `Err` from
/// the closure and a panic that unwinds through it.
pub struct Transaction<'a> {
    conn: &'a mut Connection,
    /// Set once COMMIT has been sent, so `Drop` leaves the outcome alone.
    finished: bool,
}

impl Transaction<'_> {
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        self.conn.query(sql, params)
    }

    pub fn batch_execute(&mut self, sql: &str) -> Result<Rows, PgError> {
        self.conn.batch_execute(sql)
    }

    /// COMMIT, judged by the ReadyForQuery status rather than the command tag. A transaction the server already
    /// failed (status `E`) is never sent COMMIT: it is rolled back on drop and the call is an error. One the closure
    /// ended itself (status `I`) is an error too, because its atomicity is no longer this guard's to promise.
    fn commit(mut self) -> Result<(), PgError> {
        match self.conn.tx_status {
            b'T' => {}
            b'E' => {
                return Err(PgError::Protocol(
                    "a statement in the transaction failed, so it was rolled back".into(),
                ))
            }
            _ => {
                self.finished = true;
                return Err(PgError::Protocol(
                    "the transaction was ended inside the closure".into(),
                ));
            }
        }
        self.finished = true;
        let sent = self.conn.batch_execute("COMMIT");
        if sent.is_err() && self.conn.tx_status != b'I' {
            self.conn.rollback_quietly();
        }
        sent.map(|_| ())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.conn.rollback_quietly();
        }
    }
}

pub struct Connection {
    stream: Stream,
    /// Bytes read from the socket that do not yet form a whole backend message.
    inbox: BytesMut,
    notifications: VecDeque<Notification>,
    broken: bool,
    tx_status: u8,
}

fn protocol(e: impl fmt::Display) -> PgError {
    PgError::Protocol(e.to_string())
}

fn server_error(body: &ErrorResponseBody) -> PgError {
    let (mut code, mut severity, mut message) = (String::new(), String::new(), String::new());
    let mut fields = body.fields();
    while let Ok(Some(field)) = fields.next() {
        let value = String::from_utf8_lossy(field.value_bytes()).into_owned();
        match field.type_() {
            b'C' => code = value,
            b'S' => severity = value,
            b'M' => message = value,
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

/// Encode with one of the codec's frontend functions into a fresh buffer.
fn encode(write: impl FnOnce(&mut BytesMut) -> io::Result<()>) -> Result<BytesMut, PgError> {
    let mut buf = BytesMut::new();
    write(&mut buf).map_err(protocol)?;
    Ok(buf)
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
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
        let local = is_local(&o.host);
        if local && tls.is_some() {
            return Err(PgError::Tls(
                "TLS is not offered on a local socket, and plain text is not an option".into(),
            ));
        }
        let mut sock = dial(o)?;
        if !local {
            sock.set_nodelay(true)?;
        }
        sock.set_read_timeout(o.timeout)?;
        sock.set_write_timeout(o.timeout)?;
        let stream = match tls {
            None => Stream::Plain(sock),
            Some(cfg) => {
                let mut request = BytesMut::new();
                frontend::ssl_request(&mut request);
                sock.write_all(&request)?;
                // The server answers the TLS request with one byte, S or N.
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
            inbox: BytesMut::new(),
            notifications: VecDeque::new(),
            broken: false,
            tx_status: b'I',
        };
        let statement_timeout = o
            .statement_timeout
            .map(|d| d.as_millis().clamp(1, i32::MAX as u128).to_string());
        let mut params = vec![
            ("user", o.user.as_str()),
            ("database", o.database.as_str()),
            ("client_encoding", "UTF8"),
        ];
        if let Some(ms) = &statement_timeout {
            // A bare number is milliseconds, the parameter's base unit.
            params.push(("statement_timeout", ms.as_str()));
        }
        let startup = encode(|buf| frontend::startup_message(params.iter().copied(), buf))?;
        c.send(&startup)?;
        if local && o.password.expose().is_empty() {
            c.accept_without_password()?;
        } else {
            c.authenticate(o.password.expose())?;
        }
        c.until_ready()?;
        Ok(c)
    }

    fn send(&mut self, msg: &[u8]) -> Result<(), PgError> {
        let r = self
            .stream
            .write_all(msg)
            .and_then(|()| self.stream.flush());
        r.map_err(|e| {
            self.broken = true;
            e.into()
        })
    }

    /// The next backend message. Any failure poisons the connection.
    fn read(&mut self) -> Result<Message, PgError> {
        self.next_message(None).inspect_err(|_| {
            self.broken = true;
        })
    }

    /// Parse the next whole message from the inbox, reading from the socket until one is there. With a deadline, each
    /// read waits only for the time left.
    fn next_message(&mut self, deadline: Option<Instant>) -> Result<Message, PgError> {
        loop {
            if let Some(header) = Header::parse(&self.inbox).map_err(protocol)? {
                if header.len() as usize > MAX_MESSAGE {
                    return Err(PgError::Protocol("bad message length".into()));
                }
            }
            if let Some(message) = Message::parse(&mut self.inbox).map_err(protocol)? {
                return Ok(message);
            }
            let mut chunk = [0u8; READ_CHUNK];
            let n = match deadline {
                None => self.stream.read(&mut chunk),
                Some(deadline) => self.read_before(&mut chunk, deadline),
            };
            match n {
                Ok(0) => return Err(PgError::Closed),
                Ok(n) => self.inbox.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn read_before(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<usize> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "notification wait expired",
            ));
        }
        self.stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        self.stream.read(buf)
    }

    /// True after an I/O or framing failure. A broken connection must be dropped, not reused.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// True when the server ended this idle connection, for example after `pg_terminate_backend`. A holder of one
    /// connection asks before it reuses it, as the pool does at checkout. Never ask in the middle of a query. The answer
    /// comes from what has already arrived: the call never waits.
    pub fn idle_peer_closed(&self) -> bool {
        // An ErrorResponse waiting on an idle connection is the server saying goodbye.
        if self.inbox.first() == Some(&b'E') {
            return true;
        }
        self.stream.peer_closed()
    }

    fn ready_status(&mut self, status: u8) -> Result<(), PgError> {
        if !matches!(status, b'I' | b'T' | b'E') {
            self.broken = true;
            return Err(PgError::Protocol("bad ReadyForQuery status".into()));
        }
        self.tx_status = status;
        Ok(())
    }

    pub(crate) fn ready_for_reuse(&mut self) -> bool {
        if self.broken {
            return false;
        }
        if self.tx_status != b'I' && self.batch_execute("ROLLBACK").is_err() {
            return false;
        }
        !self.broken && self.tx_status == b'I'
    }

    /// A local endpoint that holds the credential itself, such as the CCSD Postgres broker, answers the startup with
    /// `AuthenticationOk`. This connection holds no password, so any request for one is refused and nothing is sent.
    fn accept_without_password(&mut self) -> Result<(), PgError> {
        match self.read()? {
            Message::AuthenticationOk => Ok(()),
            Message::ErrorResponse(body) => Err(server_error(&body)),
            Message::AuthenticationSasl(_)
            | Message::AuthenticationCleartextPassword
            | Message::AuthenticationMd5Password(_)
            | Message::AuthenticationKerberosV5
            | Message::AuthenticationScmCredential
            | Message::AuthenticationGss
            | Message::AuthenticationSspi => Err(PgError::Auth(
                "the local endpoint asked for a password, and this connection holds none".into(),
            )),
            _ => Err(PgError::Protocol("unexpected message during auth".into())),
        }
    }

    /// SCRAM-SHA-256 only. The exchange itself, SASLprep included, is the codec's `ScramSha256`. Success needs the
    /// server's proof, so a server that skips straight to AuthenticationOk is refused.
    fn authenticate(&mut self, password: &str) -> Result<(), PgError> {
        let mut scram: Option<ScramSha256> = None;
        let mut server_verified = false;
        loop {
            match self.read()? {
                Message::ErrorResponse(body) => return Err(server_error(&body)),
                Message::AuthenticationOk if server_verified => return Ok(()),
                Message::AuthenticationOk => {
                    return Err(PgError::Auth("SCRAM server proof was not verified".into()))
                }
                Message::AuthenticationSasl(body) if scram.is_none() => {
                    let offered = body.mechanisms().collect::<Vec<_>>().map_err(protocol)?;
                    if !offered.contains(&SCRAM_SHA_256) {
                        return Err(PgError::Auth("server offers no SCRAM-SHA-256".into()));
                    }
                    // Melt does not send channel binding, so the gs2 header says the client does not support it.
                    let client =
                        ScramSha256::new(password.as_bytes(), ChannelBinding::unsupported());
                    let msg = encode(|buf| {
                        frontend::sasl_initial_response(SCRAM_SHA_256, client.message(), buf)
                    })?;
                    self.send(&msg)?;
                    scram = Some(client);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let client = scram
                        .as_mut()
                        .ok_or_else(|| PgError::Protocol("unexpected SASL continue".into()))?;
                    client
                        .update(body.data())
                        .map_err(|e| PgError::Auth(e.to_string()))?;
                    let msg = encode(|buf| frontend::sasl_response(client.message(), buf))?;
                    self.send(&msg)?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let client = scram
                        .as_mut()
                        .ok_or_else(|| PgError::Protocol("unexpected SASL final".into()))?;
                    client
                        .finish(body.data())
                        .map_err(|e| PgError::Auth(e.to_string()))?;
                    server_verified = true;
                }
                Message::AuthenticationCleartextPassword
                | Message::AuthenticationMd5Password(_) => {
                    return Err(PgError::Auth(
                        "server requested a weaker method than SCRAM-SHA-256".into(),
                    ))
                }
                Message::AuthenticationKerberosV5
                | Message::AuthenticationScmCredential
                | Message::AuthenticationGss
                | Message::AuthenticationGssContinue(_)
                | Message::AuthenticationSspi => {
                    return Err(PgError::Auth("unsupported auth method".into()))
                }
                _ => return Err(PgError::Protocol("unexpected message during auth".into())),
            }
        }
    }

    fn until_ready(&mut self) -> Result<(), PgError> {
        loop {
            match self.read()? {
                Message::ReadyForQuery(body) => return self.ready_status(body.status()),
                Message::ErrorResponse(body) => return Err(server_error(&body)),
                Message::NotificationResponse(body) => self.stash_notification(&body),
                _ => {}
            }
        }
    }

    fn stash_notification(&mut self, body: &NotificationResponseBody) {
        if let (Ok(channel), Ok(payload)) = (body.channel(), body.message()) {
            self.notifications.push_back(Notification {
                pid: body.process_id(),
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
        self.send(&extended(sql, params)?)?;
        self.collect(false)
    }

    /// Run one statement once for each parameter list in `rows`, in one round trip. Each list gets its own Parse,
    /// Bind, Describe, Execute and Sync, so each run is its own transaction: it commits or fails on its own. Returns one
    /// result for each list, in order. A refused run does not stop the ones after it, and the connection stays usable.
    ///
    /// The outer error means the call as a whole failed. Before anything is sent, that is a NUL byte in `sql`, a list
    /// that cannot be encoded, or a transaction that is already open. After that it is an I/O or framing failure, which
    /// breaks the connection and leaves unknown which runs committed.
    pub fn query_pipelined<'p, P: AsRef<[Option<&'p str>]>>(
        &mut self,
        sql: &str,
        rows: &[P],
    ) -> Result<Vec<Result<Rows, PgError>>, PgError> {
        no_nul(sql)?;
        if self.tx_status != b'I' {
            return Err(PgError::Protocol(
                "a pipeline cannot run inside an open transaction".into(),
            ));
        }
        let mut out = BytesMut::new();
        for params in rows {
            let params = params.as_ref();
            if params.len() > i16::MAX as usize {
                return Err(PgError::Protocol("too many parameters".into()));
            }
            out.extend_from_slice(&extended(sql, params)?);
        }
        self.send_while_reading(&out)?;
        rows.iter()
            .map(|_| match self.collect(false) {
                Err(e) if self.broken => Err(e),
                result => Ok(result),
            })
            .collect()
    }

    /// Write all of `out`, keeping every byte that arrives meanwhile in the inbox. A server stops reading requests while
    /// its replies are not read, so a write that does not read can deadlock once both directions outgrow the socket
    /// buffers. The socket's timeout bounds how long neither direction may move.
    fn send_while_reading(&mut self, out: &[u8]) -> Result<(), PgError> {
        let idle_limit = self.stream.read_timeout()?;
        let sent = self
            .stream
            .set_nonblocking(true)
            .and_then(|()| self.pump(out, idle_limit));
        let restored = self.stream.set_nonblocking(false);
        sent.and(restored).map_err(|e| {
            self.broken = true;
            e.into()
        })
    }

    fn pump(&mut self, out: &[u8], idle_limit: Option<Duration>) -> io::Result<()> {
        let mut at = 0;
        let mut nap = PUMP_NAP.0;
        let mut quiet_since = Instant::now();
        while at < out.len() || self.stream.wants_write() {
            let (taken, sent) = self.stream.try_write(&out[at..])?;
            at += taken;
            let received = self.stream.try_read(&mut self.inbox)?;
            if sent || received {
                nap = PUMP_NAP.0;
                quiet_since = Instant::now();
                continue;
            }
            if idle_limit.is_some_and(|limit| quiet_since.elapsed() >= limit) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the server neither read nor replied",
                ));
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(PUMP_NAP.1);
        }
        Ok(())
    }

    /// Run SQL with no parameters. It may hold several statements. Returns the last result.
    pub fn batch_execute(&mut self, sql: &str) -> Result<Rows, PgError> {
        no_nul(sql)?;
        let msg = encode(|buf| frontend::query(sql, buf))?;
        self.send(&msg)?;
        let result = self.collect(true)?;
        if sql.trim().eq_ignore_ascii_case("commit") && result.tag == "ROLLBACK" {
            return Err(PgError::Protocol(
                "the transaction was rolled back instead of committed".into(),
            ));
        }
        Ok(result)
    }

    /// Run `f` inside one transaction. `Ok` commits. `Err` rolls back and returns the error. A panic rolls back as it
    /// unwinds through the guard, and the panic carries on. A failed COMMIT is an error, and so is a closure that
    /// returns `Ok` after a statement failed.
    pub fn transaction<T, E: From<PgError>>(
        &mut self,
        f: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        if self.tx_status != b'I' {
            return Err(PgError::Protocol(
                "a transaction is already open on this connection".into(),
            )
            .into());
        }
        self.batch_execute("BEGIN")?;
        let mut tx = Transaction {
            conn: &mut *self,
            finished: false,
        };
        let value = f(&mut tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// ROLLBACK that cannot mask the real error. A connection that cannot roll back is marked broken so the pool drops it.
    /// It never panics, because the transaction guard calls it while a panic unwinds.
    fn rollback_quietly(&mut self) {
        if self.broken {
            return;
        }
        if self.tx_status != b'I' && self.batch_execute("ROLLBACK").is_err() {
            self.broken = true;
        }
    }

    /// Read until ReadyForQuery. After an error the stream is drained so the connection stays usable.
    fn collect(&mut self, keep_last: bool) -> Result<Rows, PgError> {
        let mut rows = Rows::default();
        let mut failure: Option<PgError> = None;
        loop {
            match self.read()? {
                Message::ReadyForQuery(body) => {
                    self.ready_status(body.status())?;
                    return failure.map_or(Ok(rows), Err);
                }
                Message::ErrorResponse(body) => {
                    if failure.is_none() {
                        failure = Some(server_error(&body));
                    }
                }
                Message::NotificationResponse(body) => self.stash_notification(&body),
                Message::RowDescription(body) => {
                    if keep_last {
                        rows = Rows::default();
                    }
                    rows.columns = column_names(&body).inspect_err(|_| {
                        self.broken = true;
                    })?;
                }
                Message::DataRow(body) => rows.rows.push(row_values(&body).inspect_err(|_| {
                    self.broken = true;
                })?),
                Message::CommandComplete(body) => {
                    if keep_last && !rows.tag.is_empty() {
                        rows = Rows::default();
                    }
                    rows.tag = body
                        .tag()
                        .map_err(|e| {
                            self.broken = true;
                            protocol(e)
                        })?
                        .to_string();
                }
                Message::CopyInResponse(_)
                | Message::CopyOutResponse(_)
                | Message::CopyData(_)
                | Message::CopyDone => {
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
    ///
    /// A timeout between messages leaves the connection usable. A timeout in the middle of a message breaks it.
    pub fn wait_notification(&mut self, wait: Duration) -> Result<Option<Notification>, PgError> {
        if let Some(n) = self.notifications.pop_front() {
            return Ok(Some(n));
        }
        let old = self.stream.read_timeout()?;
        let deadline = Instant::now()
            .checked_add(wait)
            .unwrap_or_else(Instant::now);
        let result = loop {
            match self.next_message(Some(deadline)) {
                Ok(Message::NotificationResponse(body)) => {
                    self.stash_notification(&body);
                    if let Some(n) = self.notifications.pop_front() {
                        break Ok(Some(n));
                    }
                }
                Ok(_) => continue,
                Err(PgError::Io(e)) if is_timeout(&e) && self.inbox.is_empty() => break Ok(None),
                Err(e) => {
                    self.broken = true;
                    break Err(e);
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

/// A host that starts with `/` names a directory that holds the server's socket, as libpq reads it.
pub(crate) fn is_local(host: &str) -> bool {
    host.starts_with('/')
}

/// The local socket for `host=<dir> port=<n>`: `<dir>/.s.PGSQL.<n>`.
pub(crate) fn local_socket_path(dir: &str, port: u16) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!(".s.PGSQL.{port}"))
}

/// Open the socket. With a timeout, every resolved address shares one deadline.
///
/// A local socket comes back in a `TcpStream` handle built from its file descriptor. That handle's calls (`read`,
/// `write`, `peek`, the read and write timeouts) are the plain socket system calls, which act the same on a Unix
/// stream socket, so the rest of the connection has one stream type. `set_nodelay` is TCP only and is never called on
/// it. A connect to a local socket does not wait on the network, so it takes no deadline.
fn dial(o: &ConnectOptions) -> Result<TcpStream, PgError> {
    if is_local(&o.host) {
        let path = local_socket_path(&o.host, o.port);
        let sock = UnixStream::connect(&path).map_err(|e| {
            PgError::Io(io::Error::new(
                e.kind(),
                format!("cannot connect to {}: {e}", path.display()),
            ))
        })?;
        return Ok(TcpStream::from(OwnedFd::from(sock)));
    }
    let Some(timeout) = o.timeout else {
        return Ok(TcpStream::connect((o.host.as_str(), o.port))?);
    };
    let deadline = Instant::now().checked_add(timeout);
    let mut last_error = None;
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
            Ok(socket) => return Ok(socket),
            Err(error) => last_error = Some(error),
        }
    }
    Err(PgError::Io(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no Postgres address")
    })))
}

/// One statement through the extended protocol: Parse, Bind, Describe portal, Execute, Sync. Parameter types are left
/// for the server to infer. Every parameter and every result column travels as text.
fn extended(sql: &str, params: &[Option<&str>]) -> Result<BytesMut, PgError> {
    let mut buf = BytesMut::new();
    frontend::parse("", sql, [], &mut buf).map_err(protocol)?;
    frontend::bind(
        "",
        "",
        [],
        params.iter().copied(),
        |value, buf| match value {
            Some(v) => {
                buf.extend_from_slice(v.as_bytes());
                Ok(IsNull::No)
            }
            None => Ok(IsNull::Yes),
        },
        [],
        &mut buf,
    )
    .map_err(|e| match e {
        frontend::BindError::Conversion(e) => protocol(e),
        frontend::BindError::Serialization(e) => protocol(e),
    })?;
    frontend::describe(b'P', "", &mut buf).map_err(protocol)?;
    frontend::execute("", 0, &mut buf).map_err(protocol)?;
    frontend::sync(&mut buf);
    Ok(buf)
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut buf = BytesMut::new();
        frontend::terminate(&mut buf);
        let _ = self.stream.write_all(&buf);
    }
}

fn column_names(body: &RowDescriptionBody) -> Result<Vec<String>, PgError> {
    body.fields()
        .map(|field| Ok(field.name().to_string()))
        .collect::<Vec<_>>()
        .map_err(|_| PgError::Protocol("bad RowDescription".into()))
}

fn row_values(body: &DataRowBody) -> Result<Vec<Option<String>>, PgError> {
    let bad = || PgError::Protocol("bad DataRow".into());
    let raw = body.buffer();
    body.ranges()
        .collect::<Vec<_>>()
        .map_err(|_| bad())?
        .into_iter()
        .map(|range| match range {
            None => Ok(None),
            Some(range) => {
                let bytes = raw.get(range).ok_or_else(bad)?;
                String::from_utf8(bytes.to_vec())
                    .map(Some)
                    .map_err(|_| bad())
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A backend message as the server would send it. The codec has no backend encoder, so the tests frame by hand.
    fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend(((body.len() + 4) as i32).to_be_bytes());
        out.extend(body);
        out
    }

    fn parsed(tag: u8, body: &[u8]) -> Message {
        let mut buf = BytesMut::from(&frame(tag, body)[..]);
        Message::parse(&mut buf).unwrap().expect("a whole message")
    }

    fn fake_connection() -> (Connection, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (
            Connection {
                stream: Stream::Plain(client),
                inbox: BytesMut::new(),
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
            port: 1, // never dialed: the zero deadline expires first
            user: "postgres".into(),
            password: Redacted::new(String::new()),
            database: "postgres".into(),
            timeout: Some(Duration::ZERO),
            statement_timeout: None,
        };
        assert!(matches!(
            Connection::connect(&options),
            Err(PgError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn an_error_response_in_the_inbox_means_the_server_left() {
        let (mut client, _server) = fake_connection();
        assert!(!client.idle_peer_closed());
        client.inbox.extend_from_slice(b"E");
        assert!(client.idle_peer_closed(), "with the peer still open");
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
    fn a_notification_split_across_reads_is_delivered() {
        let (mut client, mut server) = fake_connection();
        let mut body = 7i32.to_be_bytes().to_vec();
        body.extend(b"chan\0hello\0");
        let message = frame(b'A', &body);
        let (first, rest) = message.split_at(6);
        server.write_all(first).unwrap();
        let rest = rest.to_vec();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            server.write_all(&rest).unwrap();
            server
        });
        let n = client
            .wait_notification(Duration::from_secs(5))
            .unwrap()
            .expect("a notification");
        assert_eq!(
            (n.pid, n.channel.as_str(), n.payload.as_str()),
            (7, "chan", "hello")
        );
        assert!(!client.is_broken());
        drop(writer.join());
    }

    #[test]
    fn authentication_ok_without_scram_proof_is_refused() {
        let (mut client, mut server) = fake_connection();
        server.write_all(&frame(b'R', &0i32.to_be_bytes())).unwrap();
        assert!(matches!(
            client.authenticate("password"),
            Err(PgError::Auth(_))
        ));
    }

    #[test]
    fn a_weaker_auth_method_is_refused() {
        for method in [3i32, 5] {
            let (mut client, mut server) = fake_connection();
            let mut body = method.to_be_bytes().to_vec();
            if method == 5 {
                body.extend([1, 2, 3, 4]);
            }
            server.write_all(&frame(b'R', &body)).unwrap();
            assert!(
                matches!(client.authenticate("password"), Err(PgError::Auth(m)) if m.contains("weaker")),
                "{method}"
            );
        }
    }

    #[test]
    fn a_server_with_a_bad_scram_nonce_is_refused() {
        let (mut client, mut server) = fake_connection();
        let mut offer = 10i32.to_be_bytes().to_vec();
        offer.extend(b"SCRAM-SHA-256\0\0");
        server.write_all(&frame(b'R', &offer)).unwrap();
        let mut answer = 11i32.to_be_bytes().to_vec();
        answer.extend(b"r=not-our-nonce,s=c2FsdA==,i=4096");
        server.write_all(&frame(b'R', &answer)).unwrap();
        assert!(matches!(
            client.authenticate("password"),
            Err(PgError::Auth(m)) if m.contains("nonce")
        ));
    }

    #[test]
    fn malformed_rows_and_copy_poison_the_connection() {
        for tag in *b"TDG" {
            let (mut client, mut server) = fake_connection();
            server.write_all(&frame(tag, &[])).unwrap();
            assert!(client.collect(false).is_err());
            assert!(client.is_broken(), "{tag}");
        }
    }

    #[test]
    fn a_huge_message_length_is_refused_before_it_is_read() {
        let (mut client, mut server) = fake_connection();
        let mut huge = vec![b'D'];
        huge.extend(i32::MAX.to_be_bytes());
        server.write_all(&huge).unwrap();
        assert!(matches!(client.collect(false), Err(PgError::Protocol(_))));
        assert!(client.is_broken());
    }

    #[test]
    fn batch_execute_returns_only_the_last_statement_result() {
        let (mut client, mut server) = fake_connection();
        let mut description = 1i16.to_be_bytes().to_vec();
        description.extend(b"n\0");
        description.extend([0; 18]);
        let mut row = 1i16.to_be_bytes().to_vec();
        row.extend(1i32.to_be_bytes());
        row.extend(b"1");
        for message in [
            frame(b'T', &description),
            frame(b'D', &row),
            frame(b'C', b"SELECT 1\0"),
            frame(b'C', b"INSERT 0 1\0"),
            frame(b'Z', b"I"),
        ] {
            server.write_all(&message).unwrap();
        }
        let result = client.collect(true).unwrap();
        assert_eq!(result.tag, "INSERT 0 1");
        assert!(result.columns.is_empty() && result.rows.is_empty());
    }

    #[test]
    fn error_fields_parse() {
        let Message::ErrorResponse(body) =
            parsed(b'E', b"SERROR\0C42P01\0Mrelation \"x\" does not exist\0\0")
        else {
            panic!("not an error response");
        };
        match server_error(&body) {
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
        let Message::DataRow(row) = parsed(b'D', &d) else {
            panic!("not a data row");
        };
        assert_eq!(
            row_values(&row).unwrap(),
            vec![Some("hi".to_string()), None]
        );
        let Message::DataRow(short) = parsed(b'D', &d[..5]) else {
            panic!("not a data row");
        };
        assert!(row_values(&short).is_err());

        let mut t = vec![0, 1];
        t.extend(b"id\0");
        t.extend([0u8; 18]);
        let Message::RowDescription(columns) = parsed(b'T', &t) else {
            panic!("not a row description");
        };
        assert_eq!(column_names(&columns).unwrap(), vec!["id".to_string()]);
    }

    #[test]
    fn extended_query_binds_text_values_and_null() {
        let msg = extended("select $1, $2", &[Some("ab"), None]).unwrap();
        // Parse, Bind, Describe, Execute, Sync, in that order.
        let mut tags = Vec::new();
        let mut rest = &msg[..];
        while !rest.is_empty() {
            tags.push(rest[0]);
            let len = i32::from_be_bytes([rest[1], rest[2], rest[3], rest[4]]) as usize;
            rest = &rest[len + 1..];
        }
        assert_eq!(tags, b"PBDES");
        assert!(msg.windows(2).any(|w| w == b"ab"));
        assert!(msg.windows(4).any(|w| w == (-1i32).to_be_bytes()));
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
            statement_timeout: None,
        };
        assert!(!format!("{o:?}").contains("hunter2"));
    }

    #[test]
    fn nul_in_sql_is_an_error_not_a_panic() {
        assert!(no_nul("select\0 1").is_err());
        assert!(no_nul("select 1").is_ok());
        assert!(extended("select\0 1", &[]).is_err());
    }

    /// Read one frontend message: its tag and body.
    fn frontend_message(server: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut head = [0u8; 5];
        server.read_exact(&mut head).expect("a frontend message");
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        server.read_exact(&mut body).unwrap();
        (head[0], body)
    }

    #[test]
    fn a_pipeline_sends_every_statement_before_it_waits_and_never_puts_a_value_in_the_sql() {
        let (mut client, mut server) = fake_connection();
        // A client that waits for a reply between statements never sends the third Sync: the read times out and the
        // server hangs up, so the test fails instead of hanging.
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let fake = std::thread::spawn(move || {
            let mut messages = Vec::new();
            let mut syncs = 0;
            while syncs < 3 {
                let (tag, body) = frontend_message(&mut server);
                syncs += usize::from(tag == b'S');
                messages.push((tag, body));
            }
            for _ in 0..3 {
                server.write_all(&frame(b'C', b"INSERT 0 1\0")).unwrap();
                server.write_all(&frame(b'Z', b"I")).unwrap();
            }
            messages
        });
        let sql = "insert into t (v) values ($1)";
        let hostile = "'; drop table t; -- \"select 1\"";
        let results = client
            .query_pipelined(sql, &[[Some("a")], [Some(hostile)], [None]])
            .unwrap();
        assert_eq!(results.len(), 3);
        assert!(results
            .iter()
            .all(|r| r.as_ref().unwrap().affected() == Some(1)));

        let messages = fake.join().unwrap();
        let tags: Vec<u8> = messages.iter().map(|m| m.0).collect();
        assert_eq!(tags, b"PBDESPBDESPBDES");
        let parses: Vec<&Vec<u8>> = messages
            .iter()
            .filter(|m| m.0 == b'P')
            .map(|m| &m.1)
            .collect();
        let mut expected = b"\0".to_vec();
        expected.extend(sql.as_bytes());
        expected.extend([0, 0, 0]);
        assert!(parses.iter().all(|p| **p == expected), "{parses:?}");
        let second_bind = &messages.iter().filter(|m| m.0 == b'B').nth(1).unwrap().1;
        assert!(contains(second_bind, hostile.as_bytes()));
    }

    #[test]
    fn a_pipeline_inside_an_open_transaction_is_refused_and_sends_nothing() {
        for status in *b"TE" {
            let (mut client, mut server) = fake_connection();
            client.tx_status = status;
            let e = client
                .query_pipelined("select $1", &[[Some("a")]])
                .unwrap_err();
            assert!(matches!(e, PgError::Protocol(_)), "{e}");
            assert!(!client.is_broken());
            server.set_nonblocking(true).unwrap();
            let mut byte = [0u8; 1];
            assert_eq!(
                server.read(&mut byte).unwrap_err().kind(),
                io::ErrorKind::WouldBlock,
                "nothing was sent"
            );
        }
    }

    #[test]
    fn a_pipeline_whose_server_hangs_up_fails_whole_and_breaks_the_connection() {
        let (mut client, mut server) = fake_connection();
        server.write_all(&frame(b'C', b"INSERT 0 1\0")).unwrap();
        server.write_all(&frame(b'Z', b"I")).unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(client
            .query_pipelined("select $1", &[[Some("a")], [Some("b")]])
            .is_err());
        assert!(client.is_broken());
    }

    /// A private socket directory under `TMPDIR`, removed on drop.
    struct SocketDir(std::path::PathBuf);

    impl SocketDir {
        fn new(tag: &str) -> SocketDir {
            let p = std::env::temp_dir().join(format!("mpg-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            SocketDir(p)
        }
    }

    impl Drop for SocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn local_options(dir: &SocketDir, password: &str) -> ConnectOptions {
        ConnectOptions {
            host: dir.0.display().to_string(),
            port: 6548,
            user: "app".into(),
            password: Redacted::new(password.into()),
            database: "appdb".into(),
            timeout: Some(Duration::from_secs(10)),
            statement_timeout: None,
        }
    }

    /// A local endpoint that answers the startup with `replies`, then reports the startup packet and every byte the
    /// client sent after it.
    fn local_endpoint(
        dir: &SocketDir,
        replies: Vec<u8>,
    ) -> std::thread::JoinHandle<(Vec<u8>, Vec<u8>)> {
        let path = local_socket_path(&dir.0.display().to_string(), 6548);
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut len = [0u8; 4];
            s.read_exact(&mut len).unwrap();
            let mut startup = vec![0u8; i32::from_be_bytes(len) as usize - 4];
            s.read_exact(&mut startup).unwrap();
            s.write_all(&replies).unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest);
            (startup, rest)
        })
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn a_local_endpoint_that_holds_the_credential_needs_no_password() {
        let dir = SocketDir::new("ok");
        let mut replies = frame(b'R', &0i32.to_be_bytes());
        replies.extend(frame(b'Z', b"I"));
        let server = local_endpoint(&dir, replies);
        let c = Connection::connect(&local_options(&dir, "")).expect("connect");
        assert!(!c.is_broken());
        drop(c);
        let (startup, rest) = server.join().unwrap();
        assert!(contains(&startup, b"user\0app\0"));
        assert!(contains(&startup, b"database\0appdb\0"));
        // After the startup the client sent no password message.
        assert!(rest.iter().all(|b| *b != b'p'), "{rest:?}");
    }

    #[test]
    fn a_local_endpoint_that_asks_for_a_password_gets_none() {
        let mut sasl = 10i32.to_be_bytes().to_vec();
        sasl.extend(b"SCRAM-SHA-256\0\0");
        for request in [sasl, 3i32.to_be_bytes().to_vec()] {
            let dir = SocketDir::new("ask");
            let server = local_endpoint(&dir, frame(b'R', &request));
            let e = Connection::connect(&local_options(&dir, ""))
                .err()
                .expect("refused");
            assert!(
                matches!(&e, PgError::Auth(m) if m.contains("holds none")),
                "{e}"
            );
            let (_, rest) = server.join().unwrap();
            assert!(rest.iter().all(|b| *b != b'p'), "{rest:?}");
        }
    }

    /// With a password, a local socket keeps the SCRAM rule: `AuthenticationOk` without the server's proof is refused.
    #[test]
    fn a_local_socket_with_a_password_still_requires_the_scram_proof() {
        let dir = SocketDir::new("pw");
        let server = local_endpoint(&dir, frame(b'R', &0i32.to_be_bytes()));
        let e = Connection::connect(&local_options(&dir, "secret"))
            .err()
            .expect("refused");
        assert!(matches!(&e, PgError::Auth(m) if m.contains("proof")), "{e}");
        drop(server.join());
    }

    #[test]
    fn tls_on_a_local_socket_is_refused_before_any_connection() {
        let dir = SocketDir::new("tls");
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let tls = TlsConfig {
            config: std::sync::Arc::new(config),
            server_name: None,
        };
        // Nothing listens: the refusal comes first.
        let e = Connection::connect_tls(&local_options(&dir, ""), &tls)
            .err()
            .expect("refused");
        assert!(
            matches!(&e, PgError::Tls(m) if m.contains("local socket")),
            "{e}"
        );
    }

    #[test]
    fn a_host_that_is_an_absolute_path_is_a_socket_directory() {
        assert!(is_local("/srv/ccsd/pg"));
        assert!(!is_local("127.0.0.1"));
        assert!(!is_local("db.internal"));
        assert_eq!(
            local_socket_path("/srv/ccsd/pg", 6544),
            std::path::PathBuf::from("/srv/ccsd/pg/.s.PGSQL.6544")
        );
    }
}
