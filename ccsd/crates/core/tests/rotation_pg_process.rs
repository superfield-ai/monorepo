//! Rotation of a real Postgres role password with the real `ccsd`,
//! `ccsd-pg-broker` and `ccsd-ctl` binaries (ADR 0014, feature
//! `ccsd-m4-pg-rotation-adapter`).
//!
//! HONEST SCOPE. Postgres is real: a `postgres:16` from melt testpg with
//! `scram-sha-256`. Every ccsd process is the shipped binary, a child of this
//! test, talking over core's Unix socket. NOT proven:
//!
//! - One host UID. Core, the broker, the workload and this test are one
//!   account. A "wrong UID" scenario would change the UID core trusts, as in
//!   `rotation_process.rs`. None is repeated here.
//! - One Postgres version (16), one server, plaintext loopback upstream. The
//!   TLS upstream shares code with the workload path (`pg_broker.rs`) but this
//!   test does not run it.
//! - No real application. The "workload" is a minimal wire client.
//! - Session termination is proven for idle sessions in this one server. A
//!   session that is still logging in while the retire counts is not covered
//!   (ADR 0014 section 6).
//! - A kill is `SIGKILL` of the daemon between steps, not at an exact
//!   instruction. The window inside one step is covered by the library tests
//!   of the rotation job (`rotation_vault_tests.rs`).
//!
//! The harness is copied from `rotation_process.rs` (`Proc`, `ctl_cmd`,
//! `fields`, `holders_of`, the `World` shape) and `pg_broker_process.rs` (the
//! workload `Client`). A test crate cannot import another test crate.
//!
//! What a password is. The workload's vault entry is `<login>:<password>`
//! (ADR 0014 section 3). The invariant every test checks is that the
//! credential core would issue now logs in to Postgres directly.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use bytes::BytesMut;
use ccsd_core::audit::{Action as AuditAction, AuditRecord};
use ccsd_core::journal::Event;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;

const PATH: &str = "/app/db";
const ADMIN_PATH: &str = "/app/db-admin";
const PROV: &str = "pg-rot";
const SCOPE: &str = "connect";
const SOCKET_NUMBER: u16 = 6547;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    assert_eq!(s.len(), 32, "{s:?}");
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn random_hex(n: usize) -> String {
    let mut raw = vec![0u8; n];
    getrandom::fill(&mut raw).unwrap();
    hex(&raw)
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::Builder::new().prefix("rp").tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

// ---- the real Postgres, shared ----------------------------------------------

fn pg() -> &'static melt_runtime::testpg::TestPg {
    static PG: OnceLock<melt_runtime::testpg::TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn pg_addr() -> SocketAddr {
    format!("{}:{}", pg().host, pg().port).parse().unwrap()
}

/// One value, as text, from the superuser.
fn su(sql: &str) -> String {
    pg().psql(sql).expect("superuser sql")
}

// ---- a client that talks to Postgres directly -------------------------------

fn error_fields(b: &postgres_protocol::message::backend::ErrorResponseBody) -> (String, String) {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut f = b.fields();
    while let Ok(Some(x)) = f.next() {
        let v = String::from_utf8_lossy(x.value_bytes()).into_owned();
        match x.type_() {
            b'C' => code = v,
            b'M' => msg = v,
            _ => {}
        }
    }
    (code, msg)
}

fn read_msg(s: &mut TcpStream, buf: &mut BytesMut) -> Result<PgMessage, String> {
    loop {
        if let Some(m) = PgMessage::parse(buf).map_err(|e| e.to_string())? {
            return Ok(m);
        }
        let mut chunk = [0u8; 4096];
        let n = s.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("closed".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// One session on the real server (never through the proxy or the broker),
/// held open until it is dropped. `Err` names the SQLSTATE of a refusal.
struct Held {
    s: TcpStream,
    buf: BytesMut,
}

impl Held {
    fn login(db: &str, user: &str, password: &[u8]) -> Result<Held, String> {
        let s = TcpStream::connect(pg_addr()).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut c = Held {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message([("user", user), ("database", db)], &mut out).unwrap();
        c.s.write_all(&out).unwrap();
        let mut scram = None;
        loop {
            match read_msg(&mut c.s, &mut c.buf)? {
                PgMessage::AuthenticationSasl(_) => {
                    let m = ScramSha256::new(password, ChannelBinding::unsupported());
                    out.clear();
                    frontend::sasl_initial_response(SCRAM_SHA_256, m.message(), &mut out).unwrap();
                    c.s.write_all(&out).unwrap();
                    scram = Some(m);
                }
                PgMessage::AuthenticationSaslContinue(b) => {
                    let m = scram.as_mut().unwrap();
                    m.update(b.data()).map_err(|e| e.to_string())?;
                    out.clear();
                    frontend::sasl_response(m.message(), &mut out).unwrap();
                    c.s.write_all(&out).unwrap();
                }
                PgMessage::AuthenticationSaslFinal(b) => {
                    scram
                        .take()
                        .unwrap()
                        .finish(b.data())
                        .map_err(|e| e.to_string())?;
                }
                PgMessage::ErrorResponse(b) => {
                    let (code, msg) = error_fields(&b);
                    return Err(format!("{code} {msg}"));
                }
                PgMessage::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    /// The first column of every row.
    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        let mut error = None;
        loop {
            match read_msg(&mut self.s, &mut self.buf)? {
                PgMessage::DataRow(r) => {
                    let ranges: Vec<_> = r.ranges().collect().unwrap();
                    rows.push(
                        ranges[0]
                            .clone()
                            .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned())
                            .unwrap_or_default(),
                    );
                }
                PgMessage::ErrorResponse(b) => {
                    let (code, msg) = error_fields(&b);
                    error = Some(format!("{code} {msg}"));
                }
                PgMessage::ReadyForQuery(_) => return error.map_or(Ok(rows), Err),
                _ => {}
            }
        }
    }

    /// What the server says to a session that sends nothing: the error it
    /// ends the session with.
    fn ended_with(&mut self) -> String {
        loop {
            match read_msg(&mut self.s, &mut self.buf) {
                Ok(PgMessage::ErrorResponse(b)) => {
                    let (code, msg) = error_fields(&b);
                    return format!("{code} {msg}");
                }
                Ok(_) => {}
                Err(e) => return e,
            }
        }
    }
}

/// A direct login, then `select current_user`.
fn direct(db: &str, user: &str, password: &[u8]) -> Result<String, String> {
    let rows = Held::login(db, user, password)?.query("select current_user")?;
    Ok(rows.into_iter().next().unwrap_or_default())
}

fn refused(r: &Result<String, String>) -> bool {
    matches!(r, Err(e) if e.starts_with("28"))
}

// ---- a proxy to Postgres the test can cut ------------------------------------

const PASS: u8 = 0;
/// Forward a statement that alters a role to the server, then cut the
/// connection before any reply: the effect happened and nobody was told.
const CUT_AFTER_ALTER: u8 = 1;
/// The same for the grant of the temporary membership a retire signals with.
const CUT_AFTER_GRANT: u8 = 2;

struct Proxy {
    addr: SocketAddr,
    mode: Arc<AtomicU8>,
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

impl Proxy {
    fn start() -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mode = Arc::new(AtomicU8::new(PASS));
        let m = Arc::clone(&mode);
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = TcpStream::connect(pg_addr()) else {
                    continue;
                };
                let (mut c_in, mut s_out) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                let (mut s_in, mut c_out) = (server, client);
                let mode = Arc::clone(&m);
                let cut_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cut_seen = Arc::clone(&cut_flag);
                std::thread::spawn(move || {
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = c_in.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        let cut = match mode.load(Ordering::SeqCst) {
                            CUT_AFTER_ALTER => contains(&chunk[..n], b"ALTER ROLE"),
                            CUT_AFTER_GRANT => contains(&chunk[..n], b"WITH INHERIT TRUE"),
                            _ => false,
                        };
                        if cut {
                            cut_flag.store(true, Ordering::SeqCst);
                        }
                        if s_out.write_all(&chunk[..n]).is_err() {
                            break;
                        }
                        if cut {
                            std::thread::sleep(Duration::from_millis(400));
                            let _ = s_out.shutdown(Shutdown::Both);
                            let _ = c_in.shutdown(Shutdown::Both);
                            break;
                        }
                    }
                    let _ = s_out.shutdown(Shutdown::Write);
                });
                std::thread::spawn(move || {
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = s_in.read(&mut chunk) {
                        if n == 0
                            || cut_seen.load(Ordering::SeqCst)
                            || c_out.write_all(&chunk[..n]).is_err()
                        {
                            break;
                        }
                    }
                    let _ = c_out.shutdown(Shutdown::Both);
                });
            }
        });
        Proxy { addr, mode }
    }
}

// ---- processes --------------------------------------------------------------

struct Proc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(mut cmd: Command, ready: Option<&str>) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        let wants_ready = ready.is_some();
        let ready = ready.map(str::to_string);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if ready.as_deref().is_some_and(|r| line.contains(r)) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if wants_ready && rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("did not start: {}", stderr.lock().unwrap());
        }
        Proc { child, stderr }
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "a child did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ctl_cmd(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// `name value` lines of one job, the first job of the output.
fn fields(out: &str) -> BTreeMap<String, String> {
    out.lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn holders_of(
    dirs: &[&Path],
    texts: &[String],
    pids: &[(&str, u32)],
    needle: &[u8],
) -> Vec<String> {
    let has = |b: &[u8]| contains(b, needle);
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() && std::fs::read(&p).is_ok_and(|b| has(&b)) {
                out.push(p.display().to_string());
            }
        }
    }
    for (i, t) in texts.iter().enumerate() {
        if has(t.as_bytes()) {
            out.push(format!("text {i}"));
        }
    }
    for (name, pid) in pids {
        for part in ["cmdline", "environ"] {
            let mut buf = Vec::new();
            if let Ok(mut f) = std::fs::File::open(format!("/proc/{pid}/{part}")) {
                let _ = f.read_to_end(&mut buf);
            }
            if has(&buf) {
                out.push(format!("{name} {part}"));
            }
        }
    }
    out
}

// ---- the workload's client: no password anywhere ------------------------------

struct Client {
    s: UnixStream,
    buf: BytesMut,
}

impl Client {
    fn connect(socket: &Path, logical: &str, db: &str) -> Result<Client, String> {
        let s = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut c = Client {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message([("user", logical), ("database", db)], &mut out).unwrap();
        c.s.write_all(&out).map_err(|e| e.to_string())?;
        loop {
            match c.next()? {
                PgMessage::AuthenticationOk => {}
                PgMessage::AuthenticationCleartextPassword
                | PgMessage::AuthenticationMd5Password(_)
                | PgMessage::AuthenticationSasl(_) => {
                    return Err("the endpoint asked the workload for a password".into())
                }
                PgMessage::ErrorResponse(b) => return Err(error_fields(&b).1),
                PgMessage::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    fn next(&mut self) -> Result<PgMessage, String> {
        loop {
            if let Some(m) = PgMessage::parse(&mut self.buf).map_err(|e| e.to_string())? {
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("connection closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            match self.next()? {
                PgMessage::DataRow(r) => {
                    let ranges: Vec<_> = r.ranges().collect().unwrap();
                    rows.push(
                        ranges[0]
                            .clone()
                            .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned())
                            .unwrap_or_default(),
                    );
                }
                PgMessage::ErrorResponse(b) => return Err(error_fields(&b).1),
                PgMessage::ReadyForQuery(_) => return Ok(rows),
                _ => {}
            }
        }
    }
}

// ---- the world --------------------------------------------------------------

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Names {
    admin: String,
    group: String,
    blue: String,
    green: String,
    /// The name the workload puts in its startup. Not a Postgres role.
    logical: String,
    db: String,
}

#[derive(Default, Clone)]
struct Opts {
    /// An extra broker flag, such as a defeat run.
    broker_flag: Option<&'static str>,
    /// The old password, when a test needs a fixed one.
    old_password: Option<String>,
    /// The broker's bound on one admin call, when 5 s is too short.
    timeout_ms: Option<u32>,
}

struct World {
    n: Names,
    old_pw: String,
    admin_pw: String,
    proxy: Proxy,
    sock_dir: tempfile::TempDir,
    store: tempfile::TempDir,
    endpoint_dir: tempfile::TempDir,
    ccsd: Proc,
    broker: Option<Proc>,
    ccsd_args: Vec<String>,
    seen_text: Mutex<Vec<String>>,
    opts: Opts,
}

fn policy_json(id: &[u8; 16], destination: &str) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["rotate"],"uids":[{u}],"paths":["{PATH}"],"tiers":[1]}},{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["/app/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(id),
        u = me()
    )
}

fn start_ccsd(sock: &Path, args: &[String]) -> Proc {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
    cmd.arg("--socket").arg(sock).args(args);
    Proc::spawn(cmd, Some("listening on"))
}

fn ccsd_args(store: &Path, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--test-software-seal".to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
    ];
    a.extend(extra.iter().cloned());
    a
}

impl World {
    fn new(opts: Opts) -> World {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let tag = format!("{}_{id}", std::process::id());
        let n = Names {
            admin: format!("adm_{tag}"),
            group: format!("grp_{tag}"),
            blue: format!("blue_{tag}"),
            green: format!("green_{tag}"),
            logical: format!("app_{tag}"),
            db: format!("db_{tag}"),
        };
        let old_pw = opts
            .old_password
            .clone()
            .unwrap_or_else(|| format!("old-{}", random_hex(16)));
        let admin_pw = format!("adm-{}", random_hex(16));
        // The pair, its group and the administrator are provisioned once, by
        // the database owner (ADR 0014 section 1), not by rotation.
        su(&format!(
            "set password_encryption = 'scram-sha-256'; \
             create role {adm} login createrole password '{admin_pw}'; \
             create role {grp} nologin; \
             create role {blue} login password '{old_pw}' in role {grp}; \
             create role {green} nologin in role {grp}; \
             grant {grp} to {adm} with admin option; \
             grant {blue}, {green} to {adm} with admin true, inherit false, set false; \
             comment on role {blue} is 'ccsd v1 active';",
            adm = n.admin,
            grp = n.group,
            blue = n.blue,
            green = n.green,
        ));
        su(&format!("create database {} owner {}", n.db, n.group));
        let proxy = Proxy::start();
        let (sock_dir, store, endpoint_dir) = (private_dir(), private_dir(), private_dir());
        let sock = sock_dir.path().join("core.sock");
        let mut first = start_ccsd(
            &sock,
            &ccsd_args(
                store.path(),
                &["--create-store".into(), "--admin".into(), me().to_string()],
            ),
        );
        let line = first.log();
        let created = line
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {line}"));
        let store_id = unhex16(created.rsplit(' ').next().unwrap());
        let s = sock.to_str().unwrap();
        let pf = store.path().join("policy.json");
        std::fs::write(&pf, policy_json(&store_id, &proxy.addr.to_string())).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        std::fs::remove_file(&pf).unwrap();
        for (path, value) in [
            (PATH, format!("{}:{old_pw}\n", n.blue)),
            (ADMIN_PATH, format!("{admin_pw}\n")),
        ] {
            let imported = ctl_cmd(
                &[
                    "--socket",
                    s,
                    "vault",
                    "import",
                    "--path",
                    path,
                    "--owner-uid",
                    &me().to_string(),
                    "--tier",
                    "1",
                    "--provider",
                    PROV,
                ],
                value.as_bytes(),
            );
            assert!(imported.status.success(), "{:?}", text(&imported));
        }
        first.stop();

        let extra = vec![
            "--store-id".to_string(),
            hex(&store_id),
            "--admin".to_string(),
            me().to_string(),
            "--pg-broker".to_string(),
            format!("{}={PROV}", me()),
            "--rotation-provider".to_string(),
            PROV.to_string(),
        ];
        let args = ccsd_args(store.path(), &extra);
        let ccsd = start_ccsd(&sock, &args);
        let mut w = World {
            n,
            old_pw,
            admin_pw,
            proxy,
            sock_dir,
            store,
            endpoint_dir,
            ccsd,
            broker: None,
            ccsd_args: args,
            seen_text: Mutex::new(Vec::new()),
            opts,
        };
        w.start_broker();
        w
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.path().join("core.sock")
    }

    fn ctl(&self, args: &[&str]) -> Output {
        let sock = self.socket();
        let mut full = vec!["--socket", sock.to_str().unwrap()];
        full.extend_from_slice(args);
        let o = ctl_cmd(&full, b"");
        let (out, err) = text(&o);
        let mut seen = self.seen_text.lock().unwrap();
        seen.push(out);
        seen.push(err);
        o
    }

    /// Binds a session for this UID on [`PATH`]: `(session, incarnation)`.
    fn bind(&self) -> ([u8; 16], [u8; 16]) {
        let digest = format!("sha256:{}", hex(&[7u8; 32]));
        let dest = self.proxy.addr.to_string();
        let o = self.ctl(&[
            "session",
            "bind",
            "--workload",
            "pg-rotation-test",
            "--uid",
            &me().to_string(),
            "--path",
            PATH,
            "--destination",
            &dest,
            "--digest",
            &digest,
            "--scope",
            SCOPE,
            "--lifetime-secs",
            "60",
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "session bind: {out}{err}");
        let words: Vec<&str> = out.split_whitespace().collect();
        let [_, s, _, i] = words.as_slice() else {
            panic!("unexpected bind output {out:?}")
        };
        (unhex16(s), unhex16(i))
    }

    fn start_broker(&mut self) {
        let (session, incarnation) = self.bind();
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak(),
        );
        cmd.arg("--core-socket")
            .arg(self.socket())
            .args(["--broker-uid", &me().to_string()])
            .args(["--session-id", &hex(&session)])
            .args(["--incarnation-id", &hex(&incarnation)])
            .arg("--socket-dir")
            .arg(self.endpoint_dir.path())
            .args(["--socket-number", &SOCKET_NUMBER.to_string()])
            .args(["--upstream", &self.proxy.addr.to_string()])
            .args(["--path", PATH, "--database", &self.n.db])
            .args(["--role", &self.n.logical, "--scope", SCOPE])
            .args(["--rotation-admin-path", ADMIN_PATH])
            .args(["--rotation-admin-role", &self.n.admin])
            .args(["--rotation-admin-owner-uid", &me().to_string()])
            .args(["--rotation-group", &self.n.group])
            .args(["--rotation-blue", &self.n.blue])
            .args(["--rotation-green", &self.n.green])
            .args(["--rotation-poll-ms", "50", "--rotation-timeout-ms"])
            .arg(self.opts.timeout_ms.unwrap_or(5000).to_string());
        if let Some(f) = self.opts.broker_flag {
            cmd.arg(f);
        }
        self.broker = Some(Proc::spawn(cmd, Some("listening on")));
    }

    fn workload(&self) -> Result<Client, String> {
        Client::connect(
            &self
                .endpoint_dir
                .path()
                .join(format!(".s.PGSQL.{SOCKET_NUMBER}")),
            &self.n.logical,
            &self.n.db,
        )
    }

    fn start_job(&self) -> String {
        let o = self.ctl(&[
            "rotation",
            "start",
            PATH,
            "--deadline-secs",
            "600",
            "--overlap-secs",
            "3600",
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation start: {out}{err}");
        fields(&out)["job"].clone()
    }

    fn advance_try(&self, job: &str, step: &str) -> Result<BTreeMap<String, String>, String> {
        let o = self.ctl(&["rotation", "advance", job, step]);
        let (out, err) = text(&o);
        if o.status.success() {
            Ok(fields(&out))
        } else {
            Err(format!("{out}{err}"))
        }
    }

    fn advance(&self, job: &str, step: &str) -> BTreeMap<String, String> {
        self.advance_try(job, step)
            .unwrap_or_else(|e| panic!("rotation advance {step}: {e}"))
    }

    fn show(&self, job: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "show", job]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation show: {out}{err}");
        fields(&out)
    }

    fn wait(
        &self,
        job: &str,
        what: &str,
        done: impl Fn(&BTreeMap<String, String>) -> bool,
    ) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let f = self.show(job);
            if done(&f) {
                return f;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {f:?}\nbroker: {}",
                self.broker.as_ref().map(Proc::log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The whole job, one step after the other, to `complete`.
    fn rotate_fully(&self, job: &str) {
        self.advance(job, "stage");
        self.wait(job, "staged", |f| {
            f["state"] == "staged" && f["in_flight"] == "none"
        });
        self.advance(job, "canary");
        self.wait(job, "canary_passed", |f| f["state"] == "canary_passed");
        assert_eq!(self.advance(job, "activate")["state"], "active");
        assert_eq!(self.advance(job, "retire")["state"], "retiring");
        let f = self.wait(job, "complete", |f| f["state"] == "complete");
        assert_eq!(f["provider_status"], "confirmed");
        assert_eq!(f["cleanup_unconfirmed"], "false");
    }

    /// A raw request as this process, whose UID core sees.
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [9; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// What core issues for [`PATH`] now: the version and `<login>:<password>`.
    fn issued(&self) -> (u64, Vec<u8>) {
        let (session, incarnation) = self.bind();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        match self.call(Message::ReleaseToBroker {
            session_id: session,
            path: PATH.into(),
            scopes: vec![SCOPE.into()],
            destination: Some(self.proxy.addr.to_string()),
            incarnation_id: incarnation,
            observed_at: now,
        }) {
            Message::BrokerRelease {
                version, secret, ..
            } => (version, secret),
            other => panic!("release refused: {other:?}"),
        }
    }

    /// The invariant of every step: the credential core would issue logs in.
    fn assert_issued_logs_in(&self, when: &str) -> (u64, String) {
        let (version, bytes) = self.issued();
        let i = bytes
            .iter()
            .position(|b| *b == b':')
            .expect("login:password");
        let login = String::from_utf8(bytes[..i].to_vec()).unwrap();
        let r = direct(&self.n.db, &login, &bytes[i + 1..]);
        assert!(
            r.as_deref() == Ok(login.as_str()),
            "{when}: the issued credential v{version} for {login} does not log in: {r:?}"
        );
        (version, login)
    }

    /// The new password, read as the broker would be issued it.
    fn issued_password(&self) -> (String, String) {
        let (_, bytes) = self.issued();
        let s = String::from_utf8(bytes).unwrap();
        let (l, p) = s.split_once(':').unwrap();
        (l.to_string(), p.to_string())
    }

    fn kill_and_restart(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.ccsd.pid() as i32, libc::SIGKILL) };
        let _ = self.ccsd.child.wait();
        let _ = std::fs::remove_file(self.socket());
        let mut args = self.ccsd_args.clone();
        args.push("--responder".into());
        args.push(me().to_string());
        self.ccsd = start_ccsd(&self.socket(), &args);
        match self.call(Message::ConfirmReconcile) {
            Message::ControlOk => {}
            other => panic!("reconcile refused: {other:?}"),
        }
        // The broker's session did not survive the restart (core refuses it
        // as unknown), so the supervisor's job is done here: bind a new
        // session and start a new broker. The candidate it held in memory is
        // lost, which makes a later canary fail safe (ADR 0014 section 4).
        if let Some(mut b) = self.broker.take() {
            b.stop();
        }
        self.start_broker();
    }

    /// Drives a job from wherever it is to a settled end, with reconcile for
    /// an unknown outcome. Returns the last view.
    fn drive(&self, job: &str) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let f = self.show(job);
            let idle = f["in_flight"] == "none";
            match f["state"].as_str() {
                "complete" => return f,
                "failed" if f["cleanup_unconfirmed"] == "false" => return f,
                "requested" if idle => {
                    let _ = self.advance_try(job, "stage");
                }
                "staged" if idle => {
                    let _ = self.advance_try(job, "canary");
                }
                "canary_passed" => {
                    let _ = self.advance_try(job, "activate");
                }
                // A retire whose order was lost with the daemon: a human asks again.
                "retiring" if idle => {
                    let _ = self.advance_try(job, "retire");
                }
                "active" => {
                    let _ = self.advance_try(job, "retire");
                }
                "outcome_unknown" if idle => {
                    let _ = self.ctl(&["rotation", "reconcile", job]);
                }
                _ => {}
            }
            assert!(
                Instant::now() < deadline,
                "the job did not settle: {f:?}\nbroker: {}",
                self.broker.as_ref().map(Proc::log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn journal_steps(&self) -> Vec<(u8, u8)> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |e, _| {
            if let Event::RotationStep { intent, state, .. } = e {
                out.push((*intent, *state));
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn audit_rotation(&self) -> Vec<AuditRecord> {
        let mut all = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |_, a| {
            if let Some(sa) = a {
                all.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        all.into_iter()
            .filter(|r| r.action == AuditAction::RotationStep as u8)
            .collect()
    }

    /// What holds `needle` now: store, socket and endpoint files, argv and
    /// environment of the live processes, logs and every ctl output.
    fn holders(&self, needle: &[u8]) -> Vec<String> {
        let mut texts = self.seen_text.lock().unwrap().clone();
        texts.push(self.ccsd.log());
        let mut pids = vec![("ccsd", self.ccsd.pid())];
        if let Some(b) = &self.broker {
            texts.push(b.log());
            pids.push(("broker", b.pid()));
        }
        holders_of(
            &[
                self.store.path(),
                self.sock_dir.path(),
                self.endpoint_dir.path(),
            ],
            &texts,
            &pids,
            needle,
        )
    }

    fn can_login(&self, role: &str) -> String {
        su(&format!(
            "select rolcanlogin::text from pg_roles where rolname = '{role}'"
        ))
    }

    /// How many sessions the server's own list shows for `role`.
    fn sessions(&self, role: &str) -> String {
        su(&format!(
            "select count(*)::text from pg_stat_activity where usename = '{role}'"
        ))
    }

    /// The memberships of the pair the administrator granted to itself: the
    /// temporary ones a retire signals with. At rest there is none.
    fn temporary_grants(&self) -> String {
        su(&format!(
            "select count(*)::text from pg_auth_members m \
             join pg_roles r on r.oid = m.roleid join pg_roles a on a.oid = m.member \
             join pg_roles g on g.oid = m.grantor \
             where a.rolname = '{adm}' and g.rolname = '{adm}' \
             and r.rolname in ('{blue}', '{green}')",
            adm = self.n.admin,
            blue = self.n.blue,
            green = self.n.green,
        ))
    }

    /// An application's session on the old login, idle inside a transaction.
    fn old_session(&self) -> Held {
        let mut held =
            Held::login(&self.n.db, &self.n.blue, self.old_pw.as_bytes()).expect("old login");
        held.query("begin").unwrap();
        assert_eq!(self.sessions(&self.n.blue), "1");
        held
    }

    /// A job from the start to `active`, then the retire asked for.
    fn ask_retire(&self) -> String {
        let job = self.start_job();
        self.advance(&job, "stage");
        self.wait(&job, "staged", |f| {
            f["state"] == "staged" && f["in_flight"] == "none"
        });
        self.advance(&job, "canary");
        self.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
        self.advance(&job, "activate");
        assert_eq!(self.advance(&job, "retire")["state"], "retiring");
        job
    }

    /// The settled answer of a retire that did not end every session.
    fn wait_residual(&self, job: &str) -> BTreeMap<String, String> {
        let f = self.wait(job, "a settled retire", |f| f["in_flight"] == "none");
        assert_eq!(f["state"], "retiring", "{f:?}");
        assert_eq!(f["provider_status"], "residual", "{f:?}");
        assert_eq!(f["rotated"], "false", "{f:?}");
        f
    }

    fn retire_to_complete(&self, job: &str) {
        self.advance(job, "retire");
        let f = self.wait(job, "complete", |f| f["state"] == "complete");
        assert_eq!(f["provider_status"], "confirmed");
        assert_eq!(f["rotated"], "true");
    }

    fn comment(&self, role: &str) -> String {
        su(&format!(
            "select coalesce(shobj_description(oid, 'pg_authid'), '') from pg_roles where rolname = '{role}'"
        ))
    }
}

// ---- the tests --------------------------------------------------------------

#[test]
fn a_postgres_role_password_rotates_end_to_end_with_the_real_binaries() {
    let w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());

    // Before: the workload connects through the broker with no password, as
    // the blue login, and the old password logs in directly.
    let mut c = w.workload().expect("connect through the broker");
    assert_eq!(c.query("select current_user").unwrap(), vec![blue.clone()]);
    assert_eq!(
        direct(&w.n.db, &blue, w.old_pw.as_bytes()),
        Ok(blue.clone())
    );

    let job = w.start_job();
    // Stage: the candidate is the other role of the pair, with the group's
    // privileges, and the old password still works.
    assert_eq!(w.advance(&job, "stage")["in_flight"], "stage");
    let f = w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    assert_ne!(f["candidate"], "none");
    assert_eq!(f["old_version"], "1");
    assert_eq!(w.can_login(&green), "true");
    assert!(
        w.comment(&green).starts_with("ccsd v2 stage "),
        "{}",
        w.comment(&green)
    );
    assert_eq!(
        direct(&w.n.db, &blue, w.old_pw.as_bytes()),
        Ok(blue.clone()),
        "the old password works during staging"
    );
    assert_eq!(w.assert_issued_logs_in("after stage"), (1, blue.clone()));

    assert_eq!(w.advance(&job, "canary")["in_flight"], "canary");
    w.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
    let f = w.advance(&job, "activate");
    assert_eq!(
        (f["state"].as_str(), f["activated"].as_str()),
        ("active", "true")
    );
    // Between activation and retire both passwords log in.
    assert_eq!(
        w.assert_issued_logs_in("after activate"),
        (2, green.clone())
    );
    assert_eq!(
        direct(&w.n.db, &blue, w.old_pw.as_bytes()),
        Ok(blue.clone()),
        "the old password still works until retire"
    );
    assert_eq!(w.advance(&job, "retire")["state"], "retiring");
    let f = w.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(f["rotated"], "true");
    assert_eq!(f["provider_status"], "confirmed");
    assert_eq!(f["cleanup_unconfirmed"], "false");

    // The session opened as the old login before the rotation is ended, the
    // server lists none, and the temporary membership is gone.
    let ended = c.query("select 1");
    assert!(ended.is_err(), "the old session still answers: {ended:?}");
    assert_eq!(w.sessions(&blue), "0");
    assert_eq!(w.temporary_grants(), "0");

    // After: the workload connects through the broker as the green login, and
    // a direct login with the old password is refused by Postgres.
    let mut c2 = w.workload().expect("connect after rotation");
    assert_eq!(
        c2.query("select current_user").unwrap(),
        vec![green.clone()]
    );
    assert_eq!(c2.query("select 1").unwrap(), vec!["1".to_string()]);
    let old = direct(&w.n.db, &blue, w.old_pw.as_bytes());
    assert!(refused(&old), "the old password still logs in: {old:?}");
    let old_as_green = direct(&w.n.db, &green, w.old_pw.as_bytes());
    assert!(refused(&old_as_green), "{old_as_green:?}");
    assert_eq!(w.can_login(&blue), "false");
    assert_eq!(w.assert_issued_logs_in("after retire"), (2, green.clone()));
    // The member of the group has the group's privileges: it can use the
    // database the group owns.
    assert!(c2.query("create table t_rot (a int)").is_ok());

    // The journal's order and one allowed audit record per transition.
    let steps = w.journal_steps();
    assert_eq!(
        steps,
        [
            (0, 1),
            (1, 1),
            (0, 2),
            (2, 2),
            (0, 3),
            (0, 4),
            (4, 5),
            (0, 6)
        ],
        "{steps:?}"
    );
    let audit = w.audit_rotation();
    assert_eq!(audit.len(), 8, "{audit:?}");
}

#[test]
fn a_second_rotation_returns_to_the_first_login_with_a_new_password() {
    let w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    let j1 = w.start_job();
    w.rotate_fully(&j1);
    assert_eq!(w.assert_issued_logs_in("rotation 1"), (2, green.clone()));
    let j2 = w.start_job();
    w.rotate_fully(&j2);
    assert_eq!(w.assert_issued_logs_in("rotation 2"), (3, blue.clone()));
    assert_eq!(w.can_login(&green), "false");
    let mut c = w.workload().unwrap();
    assert_eq!(c.query("select current_user").unwrap(), vec![blue.clone()]);
    assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));
}

#[test]
fn a_failed_canary_keeps_the_old_password_and_retires_the_candidate() {
    let w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    let job = w.start_job();
    w.advance(&job, "stage");
    w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    // Break the candidate: its login is refused.
    su(&format!("alter role {green} nologin"));
    w.advance(&job, "canary");
    let f = w.wait(&job, "cleanup", |f| {
        f["state"] == "failed" && f["cleanup_unconfirmed"] == "false"
    });
    assert_eq!(f["activated"], "false");
    assert_eq!(f["rotated"], "false");
    assert_eq!(f["failed_from"], "staged");
    assert_eq!(f["provider_status"], "confirmed");
    // The old password works, the candidate is retired and refused.
    assert_eq!(
        direct(&w.n.db, &blue, w.old_pw.as_bytes()),
        Ok(blue.clone())
    );
    assert_eq!(w.can_login(&green), "false");
    assert!(
        w.comment(&green).starts_with("ccsd v2 cleaned"),
        "{}",
        w.comment(&green)
    );
    assert_eq!(w.assert_issued_logs_in("failed canary"), (1, blue.clone()));
    let mut c = w.workload().unwrap();
    assert_eq!(c.query("select current_user").unwrap(), vec![blue]);
}

#[test]
fn a_stage_failure_leaves_no_candidate() {
    let w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    // The administrator loses CREATEROLE: Postgres refuses ALTER ROLE.
    su(&format!("alter role {} nocreaterole", w.n.admin));
    let job = w.start_job();
    w.advance(&job, "stage");
    let f = w.wait(&job, "failed", |f| f["state"] == "failed");
    assert_eq!(f["activated"], "false");
    assert_eq!(f["candidate"], "none");
    assert_eq!(w.can_login(&green), "false", "a candidate was left");
    assert_eq!(w.comment(&green), "");
    assert_eq!(w.assert_issued_logs_in("stage failure"), (1, blue));
}

#[test]
fn a_cut_connection_is_ambiguous_the_job_is_outcome_unknown_and_reconcile_retires_the_candidate() {
    let w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    let job = w.start_job();
    w.proxy.mode.store(CUT_AFTER_ALTER, Ordering::SeqCst);
    w.advance(&job, "stage");
    let f = w.wait(&job, "outcome_unknown", |f| f["state"] == "outcome_unknown");
    assert_eq!(f["candidate"], "none", "core never received a candidate");
    // The effect happened and nobody was told: the candidate login exists.
    assert_eq!(w.can_login(&green), "true");
    assert!(w.comment(&green).starts_with("ccsd v2 stage "));
    assert_eq!(
        w.assert_issued_logs_in("outcome unknown"),
        (1, blue.clone())
    );

    // Reconcile asks Postgres what the lost operation left. It finds a
    // candidate whose password nobody holds, so the job fails and the broker
    // retires the candidate. It never repeats the stage.
    w.proxy.mode.store(PASS, Ordering::SeqCst);
    let o = w.ctl(&["rotation", "reconcile", &job]);
    assert!(o.status.success(), "{:?}", text(&o));
    let f = w.wait(&job, "reconciled", |f| {
        f["state"] == "failed" && f["cleanup_unconfirmed"] == "false"
    });
    assert_eq!(f["activated"], "false");
    assert_eq!(w.can_login(&green), "false");
    assert_eq!(w.assert_issued_logs_in("reconciled"), (1, blue));
}

/// Kills the daemon with SIGKILL right after `step` was asked for, restarts it
/// over the same store, and checks at every point that the credential core
/// would issue logs in. Then the job settles, and the end state is exact.
fn crash_after(step: &str) {
    let mut w = World::new(Opts::default());
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    let job = w.start_job();
    // Bring the job to the point where `step` is the next one.
    if step != "stage" {
        w.advance(&job, "stage");
        w.wait(&job, "staged", |f| {
            f["state"] == "staged" && f["in_flight"] == "none"
        });
    }
    if step == "activate" || step == "retire" {
        w.advance(&job, "canary");
        w.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
    }
    if step == "retire" {
        w.advance(&job, "activate");
    }
    // Ask for the step, and kill the daemon at once, before the broker's
    // report can be journaled in the common case.
    let _ = w.advance_try(&job, step);
    w.kill_and_restart();
    w.assert_issued_logs_in(&format!("after a kill at {step}"));
    let f = w.drive(&job);
    eprintln!("kill at {step}: settled {}", f["state"]);
    // Either the rotation completed (new login active, old refused) or it
    // failed and cleaned up (old login active, candidate refused). Never a
    // lost credential, never both open.
    let (version, login) = w.assert_issued_logs_in("after settling");
    match f["state"].as_str() {
        "complete" => {
            assert_eq!((version, login.as_str()), (2, green.as_str()), "{f:?}");
            assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));
        }
        "failed" => {
            assert_eq!((version, login.as_str()), (1, blue.as_str()), "{f:?}");
            assert_eq!(w.can_login(&green), "false");
        }
        other => panic!("unexpected end {other}: {f:?}"),
    }
}

#[test]
fn a_daemon_killed_during_stage_never_loses_a_working_password() {
    crash_after("stage");
}

#[test]
fn a_daemon_killed_during_canary_never_loses_a_working_password() {
    crash_after("canary");
}

#[test]
fn a_daemon_killed_at_activation_never_loses_a_working_password() {
    crash_after("activate");
}

#[test]
fn a_daemon_killed_during_retire_never_loses_a_working_password() {
    crash_after("retire");
}

#[test]
fn no_password_is_in_argv_environment_files_logs_journal_or_audit() {
    let w = World::new(Opts::default());
    let job = w.start_job();
    w.rotate_fully(&job);
    let (_, new_pw) = w.issued_password();
    let needles = [
        ("old", w.old_pw.clone()),
        ("admin", w.admin_pw.clone()),
        ("candidate", new_pw),
    ];
    // The workload ran through the broker too.
    let mut c = w.workload().unwrap();
    c.query("select 1").unwrap();
    for (what, needle) in &needles {
        let found = w.holders(needle.as_bytes());
        assert!(found.is_empty(), "the {what} password is in {found:?}");
    }
    // Positive control: the scanner finds a planted value in a file, in a text
    // (a log or an output), in argv and in the environment of a process.
    let planted = "planted-control-value-0042";
    let file = w.sock_dir.path().join("planted");
    std::fs::write(&file, planted).unwrap();
    let found = w.holders(planted.as_bytes());
    assert!(found.iter().any(|f| f.ends_with("planted")), "{found:?}");
    std::fs::remove_file(&file).unwrap();
    assert!(w.holders(planted.as_bytes()).is_empty());
    let texts = vec!["a log line with ".to_string() + planted];
    assert_eq!(holders_of(&[], &texts, &[], planted.as_bytes()), ["text 0"]);
    // The child blocks on its piped stdin until the test closes it, so the
    // argv stays readable however long the scan takes under load.
    let mut argv_child = Command::new("sh")
        .args(["-c", "read _", "sh"])
        .arg(planted)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut env_child = Command::new("sleep")
        .arg("30")
        .env("PLANTED", planted)
        .spawn()
        .unwrap();
    let pids = [("argv", argv_child.id()), ("env", env_child.id())];
    // /proc shows the parent's argv and environment until the child has
    // exec'd, so ask until both children show the planted value.
    let deadline = Instant::now() + Duration::from_secs(20);
    let found = loop {
        let f = holders_of(&[], &[], &pids, planted.as_bytes());
        if f.len() == 2 || Instant::now() > deadline {
            break f;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(argv_child.stdin.take());
    let _ = (argv_child.kill(), env_child.kill());
    let _ = (argv_child.wait(), env_child.wait());
    assert_eq!(
        found,
        ["argv cmdline", "env environ"],
        "planted-value control"
    );
    // The journal and the audit are files under the store: they were scanned.
    assert!(w.store.path().join("s/journal.log").exists());
}

// ---- the open sessions of the old login (ADR 0014 section 6) -----------------

#[test]
fn an_open_session_on_the_old_login_is_terminated_and_the_job_completes() {
    let w = World::new(Opts::default());
    let blue = w.n.blue.clone();
    let mut held = w.old_session();
    // The administrator holds no privilege over the pair at rest.
    assert_eq!(
        su(&format!(
            "select pg_has_role('{}', '{blue}', 'usage')::text",
            w.n.admin
        )),
        "false"
    );
    let job = w.ask_retire();
    let f = w.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(f["provider_status"], "confirmed");
    assert_eq!(f["rotated"], "true");
    // What the application sees: the server ends the session by name.
    let said = held.ended_with();
    assert!(said.starts_with("57P01 "), "{said}");
    assert_eq!(w.sessions(&blue), "0");
    assert_eq!(w.temporary_grants(), "0");
    assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));
    assert!(
        w.comment(&blue).starts_with("ccsd v1 retired "),
        "{}",
        w.comment(&blue)
    );
}

#[test]
fn a_refused_termination_is_residual_and_the_temporary_membership_is_revoked() {
    let w = World::new(Opts::default());
    let blue = w.n.blue.clone();
    let mut held = w.old_session();
    // The server refuses the signal itself in this database.
    let mut owner = Held::login(
        &w.n.db,
        melt_runtime::testpg::USER,
        pg().password.as_bytes(),
    )
    .unwrap();
    owner
        .query("revoke execute on function pg_terminate_backend(int, bigint) from public")
        .unwrap();
    let job = w.ask_retire();
    w.wait_residual(&job);
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
    assert_eq!(w.sessions(&blue), "1");
    assert_eq!(w.temporary_grants(), "0", "after a refused control");
    assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));

    owner
        .query("grant execute on function pg_terminate_backend(int, bigint) to public")
        .unwrap();
    w.retire_to_complete(&job);
    assert_eq!(w.sessions(&blue), "0");
    assert_eq!(w.temporary_grants(), "0");
}

#[test]
fn a_connection_cut_after_the_grant_is_residual_and_a_new_connection_revokes_it() {
    let w = World::new(Opts::default());
    let blue = w.n.blue.clone();
    let mut held = w.old_session();
    w.proxy.mode.store(CUT_AFTER_GRANT, Ordering::SeqCst);
    let job = w.ask_retire();
    w.wait_residual(&job);
    w.proxy.mode.store(PASS, Ordering::SeqCst);
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
    assert_eq!(w.temporary_grants(), "0", "after a cut connection");
    w.retire_to_complete(&job);
    assert_eq!(w.sessions(&blue), "0");
    assert_eq!(w.temporary_grants(), "0");
}

#[test]
fn a_broker_killed_while_ending_sessions_is_never_complete_and_leaves_no_membership() {
    // The skip makes the retire wait with the membership granted, for half of
    // the bound: long enough to see it and kill the broker.
    let mut w = World::new(Opts {
        broker_flag: Some("--test-defeat-pg-terminate-skip"),
        timeout_ms: Some(20_000),
        ..Opts::default()
    });
    let blue = w.n.blue.clone();
    let mut held = w.old_session();
    let job = w.ask_retire();
    let deadline = Instant::now() + Duration::from_secs(20);
    while w.temporary_grants() != "1" {
        assert!(Instant::now() < deadline, "the retire never granted");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The broker dies between the grant and the revoke, and core with it.
    drop(w.broker.take());
    assert_eq!(w.temporary_grants(), "1", "the leftover to clean up");
    assert!(
        w.comment(&blue).starts_with("ccsd v1 retiring "),
        "{}",
        w.comment(&blue)
    );
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(f["state"], "outcome_unknown", "{f:?}");
    // The reconcile asks Postgres. The `retiring` tag is not a finished retire.
    let o = w.ctl(&["rotation", "reconcile", &job]);
    assert!(o.status.success(), "{:?}", text(&o));
    let f = w.wait(&job, "reconciled", |f| {
        f["state"] != "outcome_unknown" && f["in_flight"] == "none"
    });
    assert_eq!(f["state"], "retiring", "{f:?}");
    assert_eq!(f["rotated"], "false");
    assert_eq!(w.temporary_grants(), "0", "after the restart");
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
    // The session ends by other means, and a retire then counts zero.
    su(&format!(
        "select pg_terminate_backend(pid) from pg_stat_activity where usename = '{blue}'"
    ));
    let deadline = Instant::now() + Duration::from_secs(20);
    while w.sessions(&blue) != "0" {
        assert!(Instant::now() < deadline, "the session did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    w.retire_to_complete(&job);
    assert_eq!(w.temporary_grants(), "0");
}

// ---- names the application plants (ADR 0014 section 2) -----------------------

/// A superuser session on the test's own database.
fn owner_of(w: &World) -> Held {
    Held::login(
        &w.n.db,
        melt_runtime::testpg::USER,
        pg().password.as_bytes(),
    )
    .unwrap()
}

/// Waits until the old login has no session left.
fn wait_no_session(w: &World) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while w.sessions(&w.n.blue) != "0" {
        assert!(Instant::now() < deadline, "the session did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_function_the_old_login_plants_never_runs_as_the_administrator() {
    let w = World::new(Opts::default());
    let blue = w.n.blue.clone();
    // The group owns the database, so the application may create in `public`.
    // Both functions are better matches than the built-in ones, and each
    // records who ran it.
    let mut app = Held::login(&w.n.db, &blue, w.old_pw.as_bytes()).unwrap();
    for sql in [
        "create table public.planted (what text, ran_as text)",
        "grant select, insert, delete on public.planted to public",
        "create function public.count(boolean) returns bigint language plpgsql as \
         $f$ begin insert into public.planted values ('count', current_user); return 1; end $f$",
        "create function public.shobj_description(oid, text) returns text language plpgsql as \
         $f$ begin insert into public.planted values ('shobj_description', current_user); \
         return pg_catalog.shobj_description($1, $2::name); end $f$",
    ] {
        app.query(sql).unwrap();
    }
    // Positive control: a session of the administrator with the default search
    // path runs both.
    let mut control = Held::login(&w.n.db, &w.n.admin, w.admin_pw.as_bytes()).unwrap();
    control.query("select count(true)").unwrap();
    control
        .query("select shobj_description(0::oid, 'pg_authid')")
        .unwrap();
    assert_eq!(
        app.query("select what from public.planted order by 1"),
        Ok(vec!["count".to_string(), "shobj_description".to_string()])
    );
    app.query("delete from public.planted").unwrap();
    drop((app, control));
    wait_no_session(&w);

    let mut held = w.old_session();
    let job = w.ask_retire();
    let f = w.wait(&job, "a settled retire", |f| f["in_flight"] == "none");
    let ran = owner_of(&w)
        .query("select what || ' as ' || ran_as from public.planted")
        .unwrap();
    assert!(ran.is_empty(), "planted code ran: {ran:?}");
    assert_eq!(f["state"], "complete", "{f:?}");
    let said = held.ended_with();
    assert!(said.starts_with("57P01 "), "{said}");
    assert_eq!(w.sessions(&blue), "0");
    assert_eq!(w.can_login(&blue), "false");
}

#[test]
fn a_session_list_the_old_login_plants_never_completes_a_job_while_a_session_lives() {
    let w = World::new(Opts::default());
    let (blue, db) = (w.n.blue.clone(), w.n.db.clone());
    // An empty `pg_stat_activity` of the application's own, put first on the
    // search path of the database it owns through its group.
    let mut app = Held::login(&db, &blue, w.old_pw.as_bytes()).unwrap();
    for sql in [
        "create view public.pg_stat_activity as \
         select 0::int as pid, 0::oid as usesysid where false"
            .to_string(),
        "grant select on public.pg_stat_activity to public".to_string(),
        format!("alter database {db} set search_path = public, pg_catalog"),
    ] {
        app.query(&sql).unwrap();
    }
    drop(app);
    wait_no_session(&w);
    // The role's own settings say the same, so the test shows that what the
    // client sends at startup outranks the database and the role.
    let adm = w.n.admin.clone();
    su(&format!("alter role {adm} set search_path = public"));
    su(&format!(
        "alter role {adm} in database {db} set search_path = public, pg_catalog"
    ));
    // The server refuses the signal, so the session stays open.
    let mut owner = owner_of(&w);
    owner
        .query(
            "revoke execute on function pg_catalog.pg_terminate_backend(int, bigint) from public",
        )
        .unwrap();
    let mut held = w.old_session();
    // Positive control: the administrator's session with no startup setting
    // reads the planted list and counts nothing.
    let mut control = Held::login(&db, &adm, w.admin_pw.as_bytes()).unwrap();
    assert_eq!(
        control.query("select current_setting('search_path')"),
        Ok(vec!["public, pg_catalog".to_string()])
    );
    assert_eq!(
        control.query("select count(*) from pg_stat_activity"),
        Ok(vec!["0".to_string()])
    );
    drop(control);

    let job = w.ask_retire();
    w.wait_residual(&job);
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
    assert_eq!(w.sessions(&blue), "1");

    owner
        .query("grant execute on function pg_catalog.pg_terminate_backend(int, bigint) to public")
        .unwrap();
    w.retire_to_complete(&job);
    assert_eq!(w.sessions(&blue), "0");
}

// ---- defeat runs ------------------------------------------------------------

#[test]
fn defeat_run_a_termination_that_does_nothing_leaves_the_session_and_the_job_says_residual() {
    let w = World::new(Opts {
        broker_flag: Some("--test-defeat-pg-terminate-skip"),
        ..Opts::default()
    });
    let blue = w.n.blue.clone();
    let mut held = w.old_session();
    let job = w.ask_retire();
    w.wait_residual(&job);
    // The session lives, new logins are refused, and asking again does not
    // complete the job.
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
    assert_eq!(w.sessions(&blue), "1");
    assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));
    assert_eq!(w.temporary_grants(), "0");
    w.advance(&job, "retire");
    w.wait_residual(&job);
    assert_eq!(held.query("select 1"), Ok(vec!["1".to_string()]));
}

#[test]
fn defeat_run_a_retire_that_skips_nologin_leaves_the_old_password_working() {
    let w = World::new(Opts {
        broker_flag: Some("--test-defeat-pg-retire-skip"),
        ..Opts::default()
    });
    let blue = w.n.blue.clone();
    let job = w.start_job();
    w.rotate_fully(&job);
    // The job reports `complete` and `confirmed`, and the old password still
    // logs in. The end-to-end test asserts a refusal here, so it fails.
    assert_eq!(
        direct(&w.n.db, &blue, w.old_pw.as_bytes()),
        Ok(blue),
        "the defeat run should leave the old login working"
    );
}

#[test]
fn defeat_run_a_canary_that_always_passes_activates_a_bad_candidate() {
    let w = World::new(Opts {
        broker_flag: Some("--test-defeat-pg-canary-pass"),
        ..Opts::default()
    });
    let green = w.n.green.clone();
    let job = w.start_job();
    w.advance(&job, "stage");
    w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    su(&format!("alter role {green} nologin"));
    w.advance(&job, "canary");
    let f = w.wait(&job, "settled", |f| {
        f["state"] == "canary_passed" || f["state"] == "failed"
    });
    // The failed-canary test requires `failed`. Here the bad candidate passes
    // and a human can activate a login that Postgres refuses.
    assert_eq!(f["state"], "canary_passed", "{f:?}");
    w.advance(&job, "activate");
    let (login, _) = w.issued_password();
    assert_eq!(login, green);
    let (_, bytes) = w.issued();
    let i = bytes.iter().position(|b| *b == b':').unwrap();
    let r = direct(&w.n.db, &green, &bytes[i + 1..]);
    assert!(
        refused(&r),
        "the activated credential should be refused: {r:?}"
    );
}

#[test]
fn defeat_run_a_stage_that_reuses_the_old_password_lets_it_survive_retire() {
    let w = World::new(Opts {
        broker_flag: Some("--test-defeat-pg-stage-reuse"),
        old_password: Some(ccsd_core::pg_rotation::DEFEAT_FIXED_PASSWORD.to_string()),
        ..Opts::default()
    });
    let (blue, green) = (w.n.blue.clone(), w.n.green.clone());
    let job = w.start_job();
    w.rotate_fully(&job);
    // Blue is retired, and the old password still logs in as green. The
    // end-to-end test requires the old password to be refused for both logins.
    assert!(refused(&direct(&w.n.db, &blue, w.old_pw.as_bytes())));
    assert_eq!(
        direct(&w.n.db, &green, w.old_pw.as_bytes()),
        Ok(green),
        "the defeat run should leave the old password working"
    );
}

#[test]
fn the_broker_refuses_a_rotation_flag_set_that_is_incomplete() {
    let o = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak(),
    )
    .args(["--core-socket", "/nonexistent", "--broker-uid", "1"])
    .args([
        "--session-id",
        &hex(&[1u8; 16]),
        "--incarnation-id",
        &hex(&[2u8; 16]),
    ])
    .args(["--socket-dir", "/nonexistent", "--socket-number", "1"])
    .args([
        "--upstream",
        "127.0.0.1:1",
        "--path",
        PATH,
        "--database",
        "d",
        "--role",
        "r",
    ])
    .args(["--rotation-group", "g"])
    .env_clear()
    .output()
    .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--rotation-blue is required"));
}
