//! Rotating Platform's database password through CCSD (feature `platform-database-password-rotation-through-ccsd`,
//! procedure in `docs/operator-runbook.md`, "Secret rotation", step 5).
//!
//! REAL: Platform's own binary (the seed and the API server), a real Postgres from melt testpg (the fixture
//! provider: a real server with `scram-sha-256`), and the shipped `ccsd`, `ccsd-pg-broker` and `ccsd-ctl` binaries as
//! processes. Platform reaches the database only through the broker, with no password, as in a deployed host. The
//! rotation is the runbook's commands, run through `ccsd-ctl`. The role pair, its group and the administrator are
//! provisioned once with the database owner's tools (ADR 0014 section 1), as the runbook says.
//!
//! NOT PROVEN (evidence tier: advisory): one host UID is administrator, broker, workload and test. One Postgres
//! version. A plaintext loopback upstream (the TLS upstream is the workload path's code and is not run here). A
//! request in flight on the old role while retire ends its sessions (ADR 0014 section 6). `melt
//! deploy` does not start the broker in rotation mode, so the broker here is started by this test, as a supervisor
//! would. No real timer, no scheduled rotation (the ccsd tick is not called by the daemon yet).
//!
//! Defeat run: the procedure with its retire step skipped leaves the old password logging in.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, CLIENT_TIMEOUT, USER};

const PATH: &str = "/platform/db";
const ADMIN_PATH: &str = "/platform/db-admin";
const PROV: &str = "pg-rot";
const SCOPE: &str = "connect";
const SOCKET_NUMBER: u16 = 6561;
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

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

/// A private directory under the temp dir, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p =
            std::env::temp_dir().join(format!("pr-{tag}-{}-{}", std::process::id(), random_hex(4)));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- the binaries ------------------------------------------------------------

/// A binary of `ccsd-core`, built once per test process with cargo.
fn ccsd_bin(name: &'static str) -> PathBuf {
    static BINS: OnceLock<Mutex<BTreeMap<&'static str, PathBuf>>> = OnceLock::new();
    let mut map = BINS.get_or_init(Default::default).lock().unwrap();
    map.entry(name)
        .or_insert_with(|| {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let out = Command::new(cargo)
                .args(["build", "-q", "-p", "ccsd-core", "--bin", name])
                .arg("--message-format=json")
                .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for a ccsd binary");
            assert!(
                out.status.success(),
                "cargo build -p ccsd-core --bin {name} failed"
            );
            let stdout = String::from_utf8(out.stdout).unwrap();
            let suffix = format!("/{name}");
            PathBuf::from(
                stdout
                    .lines()
                    .filter_map(|l| l.split("\"executable\":\"").nth(1))
                    .filter_map(|r| r.split('"').next())
                    .find(|p| p.ends_with(&suffix))
                    .unwrap_or_else(|| panic!("cargo reported no {name} executable")),
            )
        })
        .clone()
}

// ---- the real Postgres, shared -----------------------------------------------

fn pg() -> &'static TestPg {
    static PG: OnceLock<TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn su(sql: &str) -> String {
    pg().psql(sql).expect("superuser sql")
}

/// Superuser SQL in one database, as the database owner's ceremony.
fn su_db(db: &str, sql: &str) -> String {
    Connection::connect(&ConnectOptions {
        host: pg().host.into(),
        port: pg().port,
        user: USER.into(),
        password: Redacted::new(pg().password.clone()),
        database: db.into(),
        timeout: Some(CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .and_then(|mut c| c.batch_execute(sql))
    .expect("superuser sql in a database")
    .rows
    .iter()
    .map(|r| {
        r.iter()
            .map(|v| v.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("|")
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// A direct login to the real server, never through the broker. `Err` is a refusal.
fn direct(db: &str, user: &str, password: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: pg().host.into(),
        port: pg().port,
        user: user.into(),
        password: Redacted::new(password.to_string()),
        database: db.into(),
        timeout: Some(CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c
        .query("select current_user", &[])
        .map_err(|e| e.to_string())?;
    Ok(rows.rows[0][0].clone().unwrap_or_default())
}

// ---- processes ---------------------------------------------------------------

/// A child with piped stderr, kept as text. Killed and reaped on drop.
struct Proc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(mut cmd: Command, ready: &str) -> Proc {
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
        let ready = ready.to_string();
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains(&ready) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(Duration::from_secs(60)).is_err() {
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
    let mut child = Command::new(ccsd_bin("ccsd-ctl"))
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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// What holds `needle`: every file under `dirs`, every text, and the argv and environment of every pid.
fn holders_of(
    dirs: &[&Path],
    texts: &[String],
    pids: &[(&str, u32)],
    needle: &[u8],
) -> Vec<String> {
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
            } else if meta.is_file() && std::fs::read(&p).is_ok_and(|b| contains(&b, needle)) {
                out.push(p.display().to_string());
            }
        }
    }
    for (i, t) in texts.iter().enumerate() {
        if contains(t.as_bytes(), needle) {
            out.push(format!("text {i}"));
        }
    }
    for (name, pid) in pids {
        for part in ["cmdline", "environ"] {
            let mut buf = Vec::new();
            if let Ok(mut f) = std::fs::File::open(format!("/proc/{pid}/{part}")) {
                let _ = f.read_to_end(&mut buf);
            }
            if contains(&buf, needle) {
                out.push(format!("{name} {part}"));
            }
        }
    }
    out
}

// ---- Platform ----------------------------------------------------------------

/// Platform's API server, reaching its database through the broker endpoint with no password.
struct Platform {
    child: Child,
    port: u16,
    dir: Dir,
    log: PathBuf,
}

impl Drop for Platform {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request(port: u16, raw: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(CLIENT_TIMEOUT)).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

const ALL_SCOPES: &str = "\"repo:create\",\"git:read\",\"git:write\"";

impl Platform {
    fn start(endpoint: &Path, logical: &str, db: &str) -> Platform {
        let dir = Dir::new("plat");
        let log = dir.0.join("platform.stderr");
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", dir.0.join("data"))
            .env("PLATFORM_GIT_PUSH_BURST", "100000")
            .env("MELT_DB_HOST", endpoint)
            .env("MELT_DB_PORT", SOCKET_NUMBER.to_string())
            .env("MELT_DB_USER", logical)
            .env("MELT_DB_NAME", db)
            .env("PLATFORM_DB_TIMEOUT_SECS", "60")
            .stderr(std::fs::File::create(&log).unwrap());
        let (child, port) = common::try_spawn_ready(&mut cmd).unwrap_or_else(|status| {
            panic!(
                "Platform did not start (exit {status:?}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            )
        });
        Platform {
            child,
            port,
            dir,
            log,
        }
    }

    /// One repository created through the API, which writes the registry row in Postgres. Returns the status line.
    fn create(&self, name: &str) -> String {
        let body = format!("{{\"sub\":\"tester\",\"scopes\":[{ALL_SCOPES}]}}");
        let res = request(
            self.port,
            &format!(
                "POST /v1/tokens HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(res.starts_with("HTTP/1.1 201"), "{res}");
        let start = res.find("\"token\":\"").expect("a token") + 9;
        let token = res[start..].split('"').next().unwrap().to_string();
        let body = format!("{{\"owner\":\"acme\",\"name\":\"{name}\"}}");
        let res = request(
            self.port,
            &format!(
                "POST /v1/repos HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        res.lines().next().unwrap_or_default().to_string()
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

// ---- the host ----------------------------------------------------------------

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Names {
    admin: String,
    group: String,
    blue: String,
    green: String,
    /// The name Platform puts in its startup. Not a Postgres role.
    logical: String,
    db: String,
}

fn policy_json(id: &[u8; 16], destination: &str) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["rotate"],"uids":[{u}],"paths":["{PATH}"],"tiers":[1]}},{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["/platform/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(id),
        u = me()
    )
}

fn start_ccsd(sock: &Path, args: &[String]) -> Proc {
    let mut cmd = Command::new(ccsd_bin("ccsd"));
    cmd.arg("--socket").arg(sock).args(args);
    Proc::spawn(cmd, "listening on")
}

/// The shipped `ccsd-seal-service`, holding core's KEK under `dir/key`: no software seal is left (feature
/// `ccsd-software-seal-retired`, ccsd ADR 0022).
struct SealService {
    _proc: Proc,
    flags: Vec<String>,
}

impl SealService {
    fn start(dir: &Path) -> SealService {
        let socket = dir.join("seal.sock");
        let mut cmd = Command::new(ccsd_bin("ccsd-seal-service"));
        cmd.arg("--dir")
            .arg(dir.join("key"))
            .arg("--socket")
            .arg(&socket);
        let proc = Proc::spawn(cmd, "listening on");
        let log = proc.log();
        let key = log
            .lines()
            .find_map(|l| l.strip_prefix("ccsd-seal-service: public key "))
            .unwrap_or_else(|| panic!("no public key line: {log}"))
            .trim()
            .to_string();
        let flags = vec![
            "--seal-service".to_string(),
            socket.display().to_string(),
            "--seal-service-uid".to_string(),
            me().to_string(),
            "--seal-service-key".to_string(),
            key,
        ];
        SealService { _proc: proc, flags }
    }
}

fn ccsd_args(store: &Path, seal: &SealService, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
    ];
    // Core keeps no KEK: the seal service's flags start with `--seal-service`.
    assert_eq!(
        seal.flags.first().map(String::as_str),
        Some("--seal-service")
    );
    a.extend(seal.flags.iter().cloned());
    a.extend(extra.iter().cloned());
    a
}

/// One Platform host: a seeded database, the role pair and its group, CCSD core, the broker in rotation mode, and
/// Platform serving through that broker.
struct Host {
    n: Names,
    old_pw: String,
    admin_pw: String,
    sock_dir: Dir,
    store: Dir,
    endpoint_dir: Dir,
    ccsd: Proc,
    _seal: SealService,
    broker: Option<Proc>,
    seen_text: Mutex<Vec<String>>,
    platform: Option<Platform>,
}

impl Host {
    fn new() -> Host {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let tag = format!("{}_{id}", std::process::id());
        let n = Names {
            admin: format!("padm_{tag}"),
            group: format!("pgrp_{tag}"),
            blue: format!("pblue_{tag}"),
            green: format!("pgreen_{tag}"),
            logical: format!("platform_{tag}"),
            db: format!("pdb_{tag}"),
        };
        let old_pw = format!("old-{}", random_hex(16));
        let admin_pw = format!("adm-{}", random_hex(16));

        // The database is created and seeded as the database owner, with Platform's own `seed` command.
        su(&format!("create database {}", n.db));
        let seed = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        )
        .arg("seed")
        .env("MELT_DB_HOST", pg().host)
        .env("MELT_DB_PORT", pg().port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg().password)
        .env("MELT_DB_NAME", &n.db)
        .env("PLATFORM_DB_TIMEOUT_SECS", "60")
        .output()
        .expect("seed runs");
        assert!(
            seed.status.success(),
            "seed: {}",
            String::from_utf8_lossy(&seed.stderr)
        );

        // Platform's tables belong to the seed's role, so the application's group needs grants on them (architecture.md,
        // "Rows cannot change"). The audit log keeps what `platform_app` holds: insert and select, never more.
        let grants = "do $$ declare t text; begin \
             for t in select tablename from pg_tables where schemaname = 'public' and tablename <> 'audit_log' loop \
             execute format('grant select, insert, update, delete on public.%I to GROUP_ROLE', t); end loop; \
             for t in select sequencename from pg_sequences where schemaname = 'public' and sequencename <> 'audit_log_id_seq' loop \
             execute format('grant usage, select on sequence public.%I to GROUP_ROLE', t); end loop; end $$;";
        let ceremony_grants = grants.replace("GROUP_ROLE", &n.group);

        // The ceremony of the runbook, once, with the database owner's tools (ADR 0014 section 1). The group holds
        // Platform's application privileges, the pair holds none of its own.
        su(&format!(
            "set password_encryption = 'scram-sha-256'; \
             create role {adm} login createrole password '{admin_pw}'; \
             create role {grp} nologin in role platform_app; \
             create role {blue} login password '{old_pw}' in role {grp}; \
             create role {green} nologin in role {grp}; \
             grant {blue}, {green}, {grp} to {adm} with admin option; \
             comment on role {blue} is 'ccsd v1 active';",
            adm = n.admin,
            grp = n.group,
            blue = n.blue,
            green = n.green,
        ));

        su_db(&n.db, &ceremony_grants);

        let (sock_dir, store, endpoint_dir) = (Dir::new("sock"), Dir::new("store"), Dir::new("ep"));
        let upstream = format!("{}:{}", pg().host, pg().port);
        let sock = sock_dir.0.join("core.sock");
        let seal = SealService::start(&store.0);
        let mut first = start_ccsd(
            &sock,
            &ccsd_args(
                &store.0,
                &seal,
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
        let pf = store.0.join("policy.json");
        std::fs::write(&pf, policy_json(&store_id, &upstream)).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        std::fs::remove_file(&pf).unwrap();
        // The secrets go in on standard input, never as arguments.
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
        let ccsd = start_ccsd(&sock, &ccsd_args(&store.0, &seal, &extra));
        let mut h = Host {
            n,
            old_pw,
            admin_pw,
            sock_dir,
            store,
            endpoint_dir,
            ccsd,
            _seal: seal,
            broker: None,
            seen_text: Mutex::new(Vec::new()),
            platform: None,
        };
        h.start_broker();
        h.platform = Some(Platform::start(&h.endpoint_dir.0, &h.n.logical, &h.n.db));
        h
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.0.join("core.sock")
    }

    fn platform(&self) -> &Platform {
        self.platform.as_ref().unwrap()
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
        let dest = format!("{}:{}", pg().host, pg().port);
        let o = self.ctl(&[
            "session",
            "bind",
            "--workload",
            "platform-db",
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
        let mut cmd = Command::new(ccsd_bin("ccsd-pg-broker"));
        cmd.arg("--core-socket")
            .arg(self.socket())
            .args(["--broker-uid", &me().to_string()])
            .args(["--session-id", &hex(&session)])
            .args(["--incarnation-id", &hex(&incarnation)])
            .arg("--socket-dir")
            .arg(&self.endpoint_dir.0)
            .args(["--socket-number", &SOCKET_NUMBER.to_string()])
            .args(["--upstream", &format!("{}:{}", pg().host, pg().port)])
            .args(["--path", PATH, "--database", &self.n.db])
            .args(["--role", &self.n.logical, "--scope", SCOPE])
            .args(["--rotation-admin-path", ADMIN_PATH])
            .args(["--rotation-admin-role", &self.n.admin])
            .args(["--rotation-admin-owner-uid", &me().to_string()])
            .args(["--rotation-group", &self.n.group])
            .args(["--rotation-blue", &self.n.blue])
            .args(["--rotation-green", &self.n.green])
            .args(["--rotation-poll-ms", "50", "--rotation-timeout-ms", "5000"]);
        self.broker = Some(Proc::spawn(cmd, "listening on"));
    }

    /// A connection as Platform makes it: through the broker, with no password.
    fn through_broker(&self) -> Result<Connection, String> {
        Connection::connect(&ConnectOptions {
            host: self.endpoint_dir.0.display().to_string(),
            port: SOCKET_NUMBER,
            user: self.n.logical.clone(),
            password: Redacted::new(String::new()),
            database: self.n.db.clone(),
            timeout: Some(Duration::from_secs(60)),
            statement_timeout: None,
        })
        .map_err(|e| e.to_string())
    }

    fn current_user_through_broker(&self) -> String {
        let mut c = self.through_broker().expect("connect through the broker");
        c.query("select current_user", &[]).unwrap().rows[0][0]
            .clone()
            .unwrap()
    }

    // ---- the runbook's commands ----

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

    fn advance(&self, job: &str, step: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "advance", job, step]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation advance {step}: {out}{err}");
        fields(&out)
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
        let deadline = Instant::now() + Duration::from_secs(60);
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

    /// The runbook's rotation: stage, canary, activate, retire. `retire` false is the defeat run.
    fn rotate(&self, job: &str, retire: bool) {
        self.advance(job, "stage");
        self.wait(job, "staged", |f| {
            f["state"] == "staged" && f["in_flight"] == "none"
        });
        self.advance(job, "canary");
        self.wait(job, "canary_passed", |f| f["state"] == "canary_passed");
        assert_eq!(self.advance(job, "activate")["state"], "active");
        if retire {
            assert_eq!(self.advance(job, "retire")["state"], "retiring");
            let f = self.wait(job, "complete", |f| f["state"] == "complete");
            assert_eq!(f["provider_status"], "confirmed");
            assert_eq!(f["cleanup_unconfirmed"], "false");
        }
    }

    /// What core issues for [`PATH`] now, as `(login, password)`, by the same call the broker makes.
    fn issued(&self) -> (String, String) {
        use std::os::unix::net::UnixStream;
        let (session, incarnation) = self.bind();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let message = ccsd_protocol::Message::ReleaseToBroker {
            session_id: session,
            path: PATH.into(),
            scopes: vec![SCOPE.into()],
            destination: Some(format!("{}:{}", pg().host, pg().port)),
            incarnation_id: incarnation,
            observed_at: now,
        };
        ccsd_protocol::write_frame(
            &mut s,
            &ccsd_protocol::Frame {
                request_id: [9; 16],
                message,
            },
        )
        .unwrap();
        match ccsd_protocol::read_frame(&mut s).unwrap().message {
            ccsd_protocol::Message::BrokerRelease { secret, .. } => {
                let t = String::from_utf8(secret).unwrap();
                let (l, p) = t.split_once(':').expect("login:password");
                (l.to_string(), p.to_string())
            }
            other => panic!("release refused: {other:?}"),
        }
    }

    /// The invariant of every step: the credential core would issue now logs in. Returns its login.
    fn assert_issued_logs_in(&self, when: &str) -> String {
        let (login, password) = self.issued();
        let r = direct(&self.n.db, &login, &password);
        assert_eq!(
            r.as_deref(),
            Ok(login.as_str()),
            "{when}: the issued credential does not log in"
        );
        login
    }

    fn can_login(&self, role: &str) -> String {
        su(&format!(
            "select rolcanlogin::text from pg_roles where rolname = '{role}'"
        ))
    }

    /// What holds `needle` now: CCSD's store, sockets and endpoint, Platform's data directory and log, the argv and
    /// environment of the live processes, the logs and every `ccsd-ctl` output.
    fn holders(&self, needle: &[u8]) -> Vec<String> {
        let mut texts = self.seen_text.lock().unwrap().clone();
        texts.push(self.ccsd.log());
        let p = self.platform();
        texts.push(std::fs::read_to_string(&p.log).unwrap_or_default());
        let mut pids = vec![("ccsd", self.ccsd.pid()), ("platform", p.pid())];
        if let Some(b) = &self.broker {
            texts.push(b.log());
            pids.push(("broker", b.pid()));
        }
        holders_of(
            &[
                &self.store.0,
                &self.sock_dir.0,
                &self.endpoint_dir.0,
                &p.dir.0,
            ],
            &texts,
            &pids,
            needle,
        )
    }
}

fn refused(r: &Result<String, String>) -> bool {
    r.is_err()
}

// ---- the tests ---------------------------------------------------------------

#[test]
fn platform_keeps_serving_while_its_database_password_rotates_through_ccsd_and_the_old_one_is_retired(
) {
    let h = Host::new();
    let (blue, green) = (h.n.blue.clone(), h.n.green.clone());

    // Before: Platform serves through the broker as blue, and the old password logs in directly.
    assert_eq!(h.current_user_through_broker(), blue);
    assert_eq!(direct(&h.n.db, &blue, &h.old_pw), Ok(blue.clone()));
    assert!(h.platform().create("before").starts_with("HTTP/1.1 201"));

    let job = h.start_job();
    h.rotate(&job, true);

    // After: the issued credential is the green login with a new password, and it logs in.
    assert_eq!(h.assert_issued_logs_in("after retire"), green);
    let (_, new_pw) = h.issued();
    assert_ne!(new_pw, h.old_pw, "rotation made no new password");
    // The old version is retired: Postgres refuses the old password for both logins, and blue cannot log in.
    let old = direct(&h.n.db, &blue, &h.old_pw);
    assert!(refused(&old), "the old password still logs in: {old:?}");
    assert!(refused(&direct(&h.n.db, &green, &h.old_pw)));
    assert_eq!(h.can_login(&blue), "false");
    assert_eq!(h.can_login(&green), "true");
    // Retire ended the sessions Platform held on the old login.
    assert_eq!(
        su(&format!(
            "select count(*) from pg_stat_activity where usename = '{blue}'"
        )),
        "0"
    );

    // Platform serves, through the broker, as the new login, with the group's privileges. The connection it held
    // across the retire was ended by the server, so the first request opens a new one.
    assert_eq!(h.current_user_through_broker(), green);
    assert!(h.platform().create("after").starts_with("HTTP/1.1 201"));
    let rows = su_db(
        &h.n.db,
        "select count(*) from repos where name in ('before', 'after')",
    );
    assert_eq!(rows, "2");

    // No credential in any argv, environment, file or log, with a positive control.
    for (what, needle) in [
        ("old", h.old_pw.clone()),
        ("admin", h.admin_pw.clone()),
        ("new", new_pw),
    ] {
        let found = h.holders(needle.as_bytes());
        assert!(found.is_empty(), "the {what} password is in {found:?}");
    }
    let planted = "planted-control-value-0042";
    let file = h.sock_dir.0.join("planted");
    std::fs::write(&file, planted).unwrap();
    assert!(h
        .holders(planted.as_bytes())
        .iter()
        .any(|f| f.ends_with("planted")));
    std::fs::remove_file(&file).unwrap();
    assert!(h.holders(planted.as_bytes()).is_empty());
    assert_eq!(
        holders_of(&[], &[format!("log {planted}")], &[], planted.as_bytes()),
        ["text 0"]
    );
    let mut argv_child = Command::new("sh")
        .args(["-c", "sleep 30", planted])
        .spawn()
        .unwrap();
    let pids = [("argv", argv_child.id())];
    let deadline = Instant::now() + Duration::from_secs(20);
    let found = loop {
        let f = holders_of(&[], &[], &pids, planted.as_bytes());
        if !f.is_empty() || Instant::now() > deadline {
            break f;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = argv_child.kill();
    let _ = argv_child.wait();
    assert_eq!(found, ["argv cmdline"], "planted-value control");
}

#[test]
fn a_second_rotation_returns_to_the_first_login_and_platform_still_serves() {
    let h = Host::new();
    let (blue, green) = (h.n.blue.clone(), h.n.green.clone());
    h.rotate(&h.start_job(), true);
    assert_eq!(h.assert_issued_logs_in("rotation 1"), green);
    h.rotate(&h.start_job(), true);
    assert_eq!(h.assert_issued_logs_in("rotation 2"), blue);
    assert_eq!(h.can_login(&green), "false");
    assert!(refused(&direct(&h.n.db, &blue, &h.old_pw)));
    assert_eq!(h.current_user_through_broker(), blue);
    assert!(h.platform().create("twice").starts_with("HTTP/1.1 201"));
}

#[test]
fn a_rotation_that_fails_at_stage_leaves_the_old_password_active_and_platform_serving() {
    let h = Host::new();
    let (blue, green) = (h.n.blue.clone(), h.n.green.clone());
    // The administrator loses CREATEROLE, so Postgres refuses `ALTER ROLE` at stage.
    su(&format!("alter role {} nocreaterole", h.n.admin));
    let job = h.start_job();
    h.advance(&job, "stage");
    let f = h.wait(&job, "failed", |f| f["state"] == "failed");
    assert_eq!(f["activated"], "false");
    assert_eq!(f["rotated"], "false");
    assert_eq!(f["candidate"], "none");
    assert_eq!(h.can_login(&green), "false", "a candidate was left");
    assert_eq!(h.assert_issued_logs_in("stage failure"), blue);
    assert_eq!(
        direct(&h.n.db, &blue, &h.old_pw),
        Ok(blue.clone()),
        "the old password still logs in"
    );
    assert_eq!(h.current_user_through_broker(), blue);
    assert!(h
        .platform()
        .create("after-stage-failure")
        .starts_with("HTTP/1.1 201"));
}

#[test]
fn a_rotation_whose_canary_fails_keeps_the_old_password_and_retires_the_candidate() {
    let h = Host::new();
    let (blue, green) = (h.n.blue.clone(), h.n.green.clone());
    let job = h.start_job();
    h.advance(&job, "stage");
    h.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    // Break the candidate: Postgres refuses its login, so the canary fails.
    su(&format!("alter role {green} nologin"));
    h.advance(&job, "canary");
    let f = h.wait(&job, "cleanup", |f| {
        f["state"] == "failed" && f["cleanup_unconfirmed"] == "false"
    });
    assert_eq!(f["activated"], "false");
    assert_eq!(f["rotated"], "false");
    assert_eq!(direct(&h.n.db, &blue, &h.old_pw), Ok(blue.clone()));
    assert_eq!(h.can_login(&green), "false");
    assert_eq!(h.assert_issued_logs_in("failed canary"), blue);
    assert_eq!(h.current_user_through_broker(), blue);
    assert!(h
        .platform()
        .create("after-canary-failure")
        .starts_with("HTTP/1.1 201"));
}

#[test]
fn defeat_run_a_procedure_that_skips_retire_leaves_the_old_password_logging_in() {
    let h = Host::new();
    let blue = h.n.blue.clone();
    let job = h.start_job();
    h.rotate(&job, false);
    // The job is `active` and never retired. The end-to-end test requires a refusal here, so it would fail.
    assert_eq!(h.show(&job)["state"], "active");
    assert_eq!(
        direct(&h.n.db, &blue, &h.old_pw),
        Ok(blue),
        "the defeat run should leave the old password working"
    );
}
