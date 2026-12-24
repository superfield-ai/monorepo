//! `melt deploy` provisions an operator's read-only telemetry role and starts its CCSD broker (feature
//! `melt-deploy-telemetry-reader-role-and-broker`, `docs/design/deploy.md`, "An operator's telemetry reader").
//!
//! REAL: a Postgres of each test's own from `melt_runtime::testpg`, the shipped `ccsd`, `ccsd-ctl` and
//! `ccsd-pg-broker` binaries as processes, `melt deploy` and `melt telemetry` as processes. The administrator's broker
//! runs under `ccsd-ctl session keep`, the operator's step. The `episodes` store is seeded as the administrator with
//! `melt_telemetry::collector::seed` (which runs `EPISODES_DDL`), and one error span is written. The spec declares
//! `telemetry_readers:`. Nothing else makes the role `telemetry_ro`, its CCSD entry or its broker: `melt deploy` does.
//!
//! NOT PROVEN (evidence tier: advisory): one host UID is CCSD administrator, broker, operator, deployer and test, the
//! one-account model. The separate-accounts refusals are unit tests (`deploy::telemetry_readers`). One Postgres
//! version, a plaintext loopback upstream.
//!
//! Defeat runs (recorded in the feature's handoff, by a code edit): granting the reader `SELECT ON ALL TABLES IN
//! SCHEMA public` fails `the_reader_reads_episodes_and_nothing_else`, and dropping the `ALTER DEFAULT PRIVILEGES`
//! statement fails `a_later_episodes_table_is_readable`.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;
mod support_ccsd_proc;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use melt_runtime::{testreap, Digest, TIER_CAP};
use melt_telemetry::model::{Row, SpanRow, TENANT_KEY};
use melt_telemetry::store::Store;
use serde_json::{json, Value};
use support::*;
use support_ccsd::{me, Dir};
use support_ccsd_proc::{
    ccsd_args, ccsd_bin, ctl_cmd, hex, start_ccsd, text, unhex16, Proc, SealService,
};

const ADMIN_PATH: &str = "/melt/db/postgres";
const READER_PATH: &str = "/melt/db/telemetry_ro";
const PROV: &str = "melt-pg";
const SCOPE: &str = "connect";
/// The number in each endpoint's socket name. No TCP port is opened.
const SOCKET: u16 = 6571;
const READER: &str = "telemetry_ro";
const DB: &str = "superfield_app";
const TRACE: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
const SERVICE: &str = "checkout";

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn runs_dir() -> PathBuf {
    PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("melt-deploy-tro")
}

fn stop_run(dir: &Path) {
    let file = dir.join("src/deploy.yaml");
    if file.exists() {
        let _ = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["deploy", "stop"])
            .arg(&file)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output();
    }
}

struct Run {
    code: i32,
    text: String,
}

/// One host: its own Postgres with database `superfield_app` holding a seeded `episodes` store, CCSD holding the
/// Postgres administrator's password with that administrator's broker running, and a deploy directory. No reader role,
/// no reader entry in CCSD and no reader broker: `melt deploy` makes those.
struct Host {
    /// First, so the deploy's broker is stopped while CCSD and Postgres still answer.
    dir: PathBuf,
    sock_dir: Dir,
    _store: Dir,
    /// The reader broker's endpoint, and the administrator broker's.
    ro_ep: Dir,
    adm_ep: Dir,
    _ccsd: Proc,
    /// The seal service that holds the store's KEK.
    _seal: SealService,
    /// The operator's `ccsd-ctl session keep` command, whose child is the administrator's broker.
    _adm_broker: Proc,
    /// Last, so Postgres stops after everything that reaches it.
    pg: TestPg,
}

fn policy_json(id: &[u8; 16], destination: &str) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["{ADMIN_PATH}","{READER_PATH}"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(id),
        u = me()
    )
}

impl Host {
    fn new(tag: &str) -> Host {
        let runs = runs_dir();
        fs::create_dir_all(&runs).unwrap();
        testreap::sweep(&runs, stop_run);
        testreap::guard(&runs);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = runs.join(format!("{}-{tag}{n}", std::process::id()));
        testreap::remove_tree(&dir);
        for d in ["cache", "layout", "src"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let pg = melt_runtime::testpg::start();
        pg.psql(&format!("create database {DB}")).unwrap();
        seed_episodes(&pg);

        let (sock_dir, store, ro_ep, adm_ep) = (
            Dir::new("trosock"),
            Dir::new("trostore"),
            Dir::new("tro"),
            Dir::new("troadm"),
        );
        let upstream = format!("{}:{}", pg.host, pg.port);
        let sock = sock_dir.0.join("core.sock");
        // No software seal is left: the store's KEK lives in a seal service (feature `ccsd-software-seal-retired`).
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
        fs::write(&pf, policy_json(&store_id, &upstream)).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        fs::remove_file(&pf).unwrap();
        // The Postgres administrator's password goes in on standard input, never as an argument.
        let imported = ctl_cmd(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                ADMIN_PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                "1",
                "--provider",
                PROV,
            ],
            format!("{}\n", pg.password).as_bytes(),
        );
        assert!(imported.status.success(), "{:?}", text(&imported));
        first.stop();
        let extra = vec![
            "--store-id".to_string(),
            hex(&store_id),
            "--admin".to_string(),
            me().to_string(),
            "--pg-broker".to_string(),
            format!("{}={PROV}", me()),
            // An unclean store starts in reconcile-required until a responder confirms it.
            "--responder".to_string(),
            me().to_string(),
        ];
        let ccsd = start_ccsd(&sock, &ccsd_args(&store.0, &seal, &extra));

        // The administrator's own broker on the database, under `ccsd-ctl session keep`.
        let mut cmd = Command::new(ccsd_bin("ccsd-ctl"));
        cmd.arg("--socket")
            .arg(&sock)
            .args(["session", "keep", "--workload", "pg-admin"])
            .args(["--uid", &me().to_string(), "--path", ADMIN_PATH])
            .args(["--destination", &upstream])
            .args(["--digest", &format!("sha256:{}", hex(&[7u8; 32]))])
            .args(["--scope", SCOPE, "--"])
            .arg(ccsd_bin("ccsd-pg-broker"))
            .arg("--core-socket")
            .arg(&sock)
            .args(["--broker-uid", &me().to_string()])
            .arg("--socket-dir")
            .arg(&adm_ep.0)
            .args(["--socket-number", &SOCKET.to_string()])
            .args(["--upstream", &upstream])
            .args(["--path", ADMIN_PATH, "--database", DB])
            .args(["--role", USER, "--scope", SCOPE]);
        let adm_broker = Proc::spawn(cmd, "listening on");
        Host {
            dir,
            sock_dir,
            _store: store,
            ro_ep,
            adm_ep,
            _ccsd: ccsd,
            _seal: seal,
            _adm_broker: adm_broker,
            pg,
        }
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.0.join("core.sock")
    }

    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    /// SQL as the superuser on the server's default database: for the cluster catalogs (`pg_roles`, `pg_authid`).
    fn su(&self, sql: &str) -> String {
        self.pg.psql(sql).expect("superuser sql")
    }

    /// A direct login as the administrator to `superfield_app`, never through a broker.
    fn admin(&self) -> Connection {
        Connection::connect(&ConnectOptions {
            host: self.pg.host.into(),
            port: self.pg.port,
            user: USER.into(),
            password: Redacted::new(self.pg.password.clone()),
            database: DB.into(),
            timeout: Some(Duration::from_secs(60)),
            statement_timeout: None,
        })
        .expect("the administrator logs in")
    }

    /// A passwordless login as the reader through its broker.
    fn reader(&self) -> Result<Connection, String> {
        Connection::connect(&ConnectOptions {
            host: self.ro_ep.0.display().to_string(),
            port: SOCKET,
            user: READER.into(),
            password: Redacted::new(String::new()),
            database: DB.into(),
            timeout: Some(Duration::from_secs(20)),
            statement_timeout: None,
        })
        .map_err(|e| e.to_string())
    }

    /// The spec: one hello service and the `telemetry_readers:` entry for this UID.
    fn spec(&self) -> String {
        let layout = self.dir.join("layout");
        let hello: Digest = write_image(&layout, &hello_image("v1")).digest;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!(
            "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt-deploy-test\nservices:\n  - name: web\n    image: hello@{hello}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\ntelemetry_readers:\n  - role: {READER}\n    database: {DB}\n    owner_uid: {uid}\n    broker: {{endpoint: {ep}, socket: {SOCKET}}}\n    admin: {{role: {USER}, endpoint: {adm}, socket: {SOCKET}}}\n    ccsd_socket: {sock}\n    upstream: '{host}:{pgport}'\n    broker_bin: {bin}\n",
            root = self.root().display(),
            layout = layout.display(),
            uid = me(),
            ep = self.ro_ep.0.display(),
            adm = self.adm_ep.0.display(),
            sock = self.socket().display(),
            host = self.pg.host,
            pgport = self.pg.port,
            bin = ccsd_bin("ccsd-pg-broker").display(),
        )
    }

    fn melt(&self, args: &[&str]) -> Run {
        let file = self.dir.join("src/deploy.yaml");
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(args)
            .arg(&file)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            // Files, not pipes: the broker and supervisor the deploy starts must not hold this call open.
            .stdout(fs::File::create(self.dir.join("melt.out")).unwrap())
            .stderr(fs::File::create(self.dir.join("melt.err")).unwrap())
            .status()
            .unwrap();
        Run {
            code: out.code().unwrap(),
            text: format!(
                "{}{}",
                fs::read_to_string(self.dir.join("melt.out")).unwrap(),
                fs::read_to_string(self.dir.join("melt.err")).unwrap()
            ),
        }
    }

    fn deploy(&self) -> Run {
        fs::write(self.dir.join("src/deploy.yaml"), self.spec()).unwrap();
        self.melt(&["deploy"])
    }

    /// Deploys and asserts exit 0.
    fn deployed(&self) -> Run {
        let run = self.deploy();
        assert_eq!(
            run.code,
            0,
            "{}\nbroker log: {}",
            run.text,
            self.broker_log()
        );
        run
    }

    fn broker_log(&self) -> String {
        fs::read_to_string(self.root().join(format!("pg-rotation/{READER}.log")))
            .unwrap_or_default()
    }

    fn supervisor_log(&self) -> String {
        fs::read_to_string(
            self.root()
                .join(format!("pg-rotation/{READER}.supervisor.log")),
        )
        .unwrap_or_default()
    }

    fn endpoint_socket(&self) -> PathBuf {
        self.ro_ep.0.join(format!(".s.PGSQL.{SOCKET}"))
    }

    /// Every running session supervisor and reader broker of this deploy, found by command line and not by any pid
    /// file: a supervisor names this run's spec, and a broker listens in the reader's endpoint.
    fn reader_processes(&self) -> Vec<i32> {
        let spec = fs::canonicalize(self.dir.join("src/deploy.yaml")).unwrap();
        let (spec, endpoint) = (
            spec.display().to_string(),
            self.ro_ep.0.display().to_string(),
        );
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
                let pair = |a: &[u8], b: &[u8]| args.windows(2).any(|w| w[0] == a && w[1] == b);
                pair(b"pg-supervise", spec.as_bytes()) || pair(b"--socket-dir", endpoint.as_bytes())
            })
            .collect()
    }

    /// What core releases for [`READER_PATH`] to a session bound for this UID, by the same call the broker makes.
    fn issued(&self) -> String {
        use std::os::unix::net::UnixStream;
        let sock = self.socket();
        let dest = format!("{}:{}", self.pg.host, self.pg.port);
        let o = ctl_cmd(
            &[
                "--socket",
                sock.to_str().unwrap(),
                "session",
                "bind",
                "--workload",
                "issued",
                "--uid",
                &me().to_string(),
                "--path",
                READER_PATH,
                "--destination",
                &dest,
                "--digest",
                &format!("sha256:{}", hex(&[7u8; 32])),
                "--scope",
                SCOPE,
                "--lifetime-secs",
                "60",
            ],
            b"",
        );
        let (out, err) = text(&o);
        assert!(o.status.success(), "session bind: {out}{err}");
        let words: Vec<&str> = out.split_whitespace().collect();
        let [_, s, _, i] = words.as_slice() else {
            panic!("unexpected bind output {out:?}")
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut s2 = UnixStream::connect(&sock).unwrap();
        s2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        ccsd_protocol::write_frame(
            &mut s2,
            &ccsd_protocol::Frame {
                request_id: [9; 16],
                message: ccsd_protocol::Message::ReleaseToBroker {
                    session_id: unhex16(s),
                    path: READER_PATH.into(),
                    scopes: vec![SCOPE.into()],
                    destination: Some(dest),
                    incarnation_id: unhex16(i),
                    observed_at: now,
                },
            },
        )
        .unwrap();
        match ccsd_protocol::read_frame(&mut s2).unwrap().message {
            ccsd_protocol::Message::BrokerRelease { secret, .. } => {
                String::from_utf8(secret).unwrap()
            }
            other => panic!("release refused: {other:?}"),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Stops the broker `melt deploy` started, by its pid file, while CCSD still runs.
        stop_run(&self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

/// The `episodes` store as the administrator, with `EPISODES_DDL`, and one error span of [`TRACE`] a minute ago.
fn seed_episodes(pg: &TestPg) {
    let opts = ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    };
    melt_telemetry::collector::seed(&opts, USER).expect("seed the episodes store");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let start = now - 60_000_000_000;
    let store = Store::new(melt_pg::Pool::new(opts, 1));
    let (written, rejected) = store
        .write(&[Row::Span(SpanRow {
            trace_id: TRACE.into(),
            span_id: "00000000000000a1".into(),
            parent_span_id: None,
            name: "pay".into(),
            kind: 2,
            start_unix_nano: start,
            end_unix_nano: start + 1_000_000,
            status_code: 2,
            status_message: Some("pool exhausted".into()),
            attributes: json!({ "error.type": "PoolExhausted" }),
            resource: json!({ "service.name": SERVICE, TENANT_KEY: "loop-dev" }),
            events: json!([]),
        })])
        .expect("write the error span");
    assert_eq!((written.spans, rejected), (1, 0));
}

fn sqlstate(r: Result<melt_pg::Rows, melt_pg::PgError>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => e
            .sqlstate()
            .map_or_else(|| format!("no sqlstate: {e}"), str::to_string),
    }
}

// ---- the tests ---------------------------------------------------------------

/// Criterion 1: one deploy makes the role with login and nothing more, starts the broker on the entry's socket, and
/// stores the password in CCSD for the UID the entry names.
#[test]
fn deploy_provisions_the_reader_and_starts_its_broker() {
    let h = Host::new("ok");
    assert_eq!(
        h.su(&format!(
            "select count(*) from pg_roles where rolname = '{READER}'"
        )),
        "0",
        "the host starts with no reader"
    );
    assert!(!h.endpoint_socket().exists());

    let run = h.deployed();
    assert!(
        run.text.contains(&format!(
            "telemetry reader {READER}: provisioned role {READER} with read on schema episodes only, and stored {READER_PATH} in CCSD for UID {}",
            me()
        )),
        "{}",
        run.text
    );
    assert!(
        run.text.contains(&format!(
            "telemetry reader {READER}: started ccsd-pg-broker at"
        )),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("started the session supervisor"),
        "{}",
        run.text
    );
    assert_eq!(
        h.su(&format!(
            "select rolcanlogin::text, rolsuper::text, rolcreaterole::text, rolcreatedb::text from pg_roles where rolname = '{READER}'"
        )),
        "true|false|false|false"
    );
    assert_eq!(
        h.su(&format!(
            "select count(*) from pg_auth_members m join pg_roles r on r.oid = m.member where r.rolname = '{READER}'"
        )),
        "0",
        "the reader is a member of no role"
    );
    // ccsd-pg-broker listens at the entry's socket, started in plain mode.
    assert!(std::os::unix::net::UnixStream::connect(h.endpoint_socket()).is_ok());
    let pid: i32 = fs::read_to_string(h.root().join(format!("pg-rotation/{READER}.pid")))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let args: Vec<String> = cmd
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    assert!(args[0].ends_with("ccsd-pg-broker"), "{args:?}");
    assert!(
        !args.iter().any(|a| a.starts_with("--rotation")),
        "{args:?}"
    );
    // CCSD holds the entry, and releases it to a session bound for this UID: the password Postgres takes for the role.
    let mut ccsd =
        melt_cred::ccsd::CcsdClient::connect(&h.socket(), Duration::from_secs(30)).unwrap();
    assert!(ccsd.vault_holds(READER_PATH).unwrap());
    let pw = h.issued();
    let mut direct = Connection::connect(&ConnectOptions {
        host: h.pg.host.into(),
        port: h.pg.port,
        user: READER.into(),
        password: Redacted::new(pw),
        database: DB.into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    })
    .expect("the released password is the role's");
    let me_is = direct.query("select current_user", &[]).unwrap();
    assert_eq!(me_is.rows[0][0].as_deref(), Some(READER));
    // And the operator's login through the broker needs no password.
    let mut c = h.reader().expect("login through the reader's broker");
    let who = c.query("select current_user", &[]).unwrap();
    assert_eq!(who.rows[0][0].as_deref(), Some(READER));
}

/// Criterion 2: `melt telemetry top` as the operator, with the reader's broker settings and no password.
#[test]
fn melt_telemetry_reads_through_the_reader_broker() {
    let h = Host::new("top");
    h.deployed();
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["telemetry", "top"])
        .env_clear()
        .env("MELT_DB_HOST", &h.ro_ep.0)
        .env("MELT_DB_PORT", SOCKET.to_string())
        .env("MELT_DB_USER", READER)
        .env("MELT_DB_NAME", DB)
        .env("MELT_OPERATOR_SCOPES", "telemetry.read")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        o.status.code(),
        Some(0),
        "stderr: {err}\nbroker log: {}",
        h.broker_log()
    );
    let reply: Value = serde_json::from_slice(&o.stdout).expect("one JSON object");
    assert_eq!(reply["schema"], "melt.telemetry/1", "{reply}");
    let items = reply["items"].as_array().expect("items");
    let group = items
        .iter()
        .find(|i| i["kind"] == "error" && i["example_trace"] == TRACE)
        .unwrap_or_else(|| panic!("the seeded error group: {reply}"));
    assert_eq!(group["key"]["service"], SERVICE, "{group}");
}

/// Criterion 3: the reader reads `episodes` and nothing else.
#[test]
fn the_reader_reads_episodes_and_nothing_else() {
    let h = Host::new("only");
    // In superfield_app, as the administrator: a table the reader must not see.
    h.admin()
        .batch_execute(
            "create table public.app_secret (s text); insert into public.app_secret values ('x')",
        )
        .unwrap();
    h.deployed();
    let mut c = h.reader().expect("login through the reader's broker");
    let n = c
        .query("select count(*)::text from episodes.spans", &[])
        .unwrap();
    assert_eq!(n.rows[0][0].as_deref(), Some("1"));
    assert_eq!(
        sqlstate(c.query(
            "insert into episodes.spans select * from episodes.spans",
            &[]
        )),
        "42501",
        "a write is refused"
    );
    assert_eq!(
        sqlstate(c.query("select count(*) from public.app_secret", &[])),
        "42501",
        "a table outside episodes is refused"
    );
    assert_eq!(
        sqlstate(c.query("create table episodes.x (i int)", &[])),
        "42501",
        "DDL is refused"
    );
}

/// Criterion 4: a table the administrator makes in `episodes` after the deploy is readable with no second deploy.
#[test]
fn a_later_episodes_table_is_readable() {
    let h = Host::new("later");
    h.deployed();
    h.admin()
        .batch_execute(
            "create table episodes.later_t (i int); insert into episodes.later_t values (7)",
        )
        .unwrap();
    let mut c = h.reader().expect("login through the reader's broker");
    let rows = c
        .query("select i::text from episodes.later_t", &[])
        .unwrap_or_else(|e| {
            panic!(
                "the later table is not readable: {} {e}",
                e.sqlstate().unwrap_or("-")
            )
        });
    assert_eq!(rows.rows[0][0].as_deref(), Some("7"));
}

/// Criterion 5: a second deploy finds the role and changes no password.
#[test]
fn a_redeploy_changes_no_password() {
    let h = Host::new("again");
    h.deployed();
    let verifier = || {
        h.su(&format!(
            "select rolpassword from pg_authid where rolname = '{READER}'"
        ))
    };
    let before = verifier();
    assert!(before.starts_with("SCRAM-SHA-256$"), "{before}");
    let run = h.deployed();
    assert!(
        run.text.contains(&format!(
            "telemetry reader {READER}: role {READER} exists, so no password changed"
        )),
        "{}",
        run.text
    );
    assert_eq!(verifier(), before, "the verifier is byte-equal");
    let mut c = h
        .reader()
        .expect("login through the reader's broker after the redeploy");
    assert!(c.query("select count(*) from episodes.spans", &[]).is_ok());
}

/// Criterion 6: the supervisor keeps the reader's session past the 60 second bound.
#[test]
fn the_reader_broker_serves_past_the_session_bound() {
    let h = Host::new("bound");
    h.deployed();
    let deployed = Instant::now();
    assert!(h.reader().is_ok());
    std::thread::sleep(Duration::from_secs(75).saturating_sub(deployed.elapsed()));
    let mut c = h.reader().unwrap_or_else(|e| {
        panic!(
            "the reader's broker stopped serving after the bound: {e}\nsupervisor log: {}\nbroker log: {}",
            h.supervisor_log(),
            h.broker_log()
        )
    });
    let who = c.query("select current_user", &[]).unwrap();
    assert_eq!(who.rows[0][0].as_deref(), Some(READER));
}

/// Criterion 7: `melt deploy stop` ends the reader's broker and its supervisor and leaves no socket.
#[test]
fn stop_ends_the_reader_broker() {
    let h = Host::new("stop");
    h.deployed();
    assert!(
        !h.reader_processes().is_empty(),
        "the deploy started the broker and its supervisor"
    );
    let run = h.melt(&["deploy", "stop"]);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text
            .contains(&format!("telemetry reader {READER}: stopped the broker")),
        "{}",
        run.text
    );
    assert!(
        run.text.contains(&format!(
            "telemetry reader {READER}: stopped the session supervisor"
        )),
        "{}",
        run.text
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !h.reader_processes().is_empty() {
        assert!(
            Instant::now() < deadline,
            "left: {:?}",
            h.reader_processes()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !h.endpoint_socket().exists(),
        "a socket is left at the endpoint"
    );
}
