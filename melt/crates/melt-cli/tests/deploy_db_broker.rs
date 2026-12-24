//! A deployed workload's database password comes from CCSD and never from a file, a mount or its environment
//! (feature `melt-deploy-db-password-via-lease`, `docs/design/deploy.md`, "Database passwords").
//!
//! Real parts: Postgres from `melt_runtime::testpg` with `scram-sha-256` logins, `melt init-host` and `melt deploy`
//! as processes, CCSD core behind its real daemon socket and the real CCSD Postgres broker in this test process
//! (`tests/support_ccsd`), and the job running as a container on melt-runtime's unprivileged tier as an ordinary
//! user. The workload is `tests/fixtures/db_probe.rs`, which records everything it can see and then connects with
//! no password. The test process stands in for what nothing does yet: it binds a CCSD session for the workload and
//! starts its broker (ccsd ADR 0013, "Not implemented"). One UID plays administrator, broker and workload, the
//! development host's limit, as in ccsd's own daemon tests.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_runtime::{testreap, Digest, TIER_CAP};
use melt_test::ccsd::{BrokeredPg, BROKERED_PG_SOCKET};
use support::*;
use support_ccsd::{files_holding, me, Dir, TestCcsd};

const ROLES: [(&str, &str); 3] = [
    ("app_rw", "superfield_app"),
    ("analytics_w", "superfield_analytics"),
    ("audit_w", "superfield_audit"),
];
/// The number in each endpoint's socket name. No TCP port is opened, and never 5432.
const SOCKET: u16 = 6551;

/// The probe as one static binary, compiled once per test binary.
fn probe_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("tests/fixtures/db_probe.rs");
        let out_dir = Path::new(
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
        .join(format!("db-probe-{}", std::process::id()));
        fs::create_dir_all(&out_dir).unwrap();
        let out = out_dir.join("probe");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(&rustc)
            .args([
                "--edition",
                "2021",
                "-C",
                "opt-level=1",
                "-C",
                "panic=abort",
            ])
            .args(["-C", "target-feature=+crt-static", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap_or_else(|e| panic!("cannot run {rustc} to build the probe: {e}"));
        assert!(status.success(), "building the static probe failed");
        out
    })
}

fn probe_image() -> Image {
    let bin = fs::read(probe_binary()).unwrap();
    let mut image = Image::new(vec![vec![
        Entry::Dir("bin"),
        file("bin/probe", &bin, 0o755),
        Entry::Dir("out"),
    ]]);
    image.entrypoint = vec!["/bin/probe".into()];
    image.env = vec!["PATH=/bin".into()];
    image
}

/// `melt init-host`'s password for `role` at epoch 1, recomputed from the phrase it printed: HKDF-SHA256 with salt
/// `melt-init-host-v1` and info `epoch:1:db-role:<role>`, base64url. A direct login to Postgres proves it is the real
/// one, so a scan for it is a scan for the real password.
fn role_password(phrase: &str, role: &str) -> String {
    let entropy = melt_auth::mnemonic::parse(phrase).unwrap();
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(b"melt-init-host-v1"), &entropy[..]);
    let mut out = [0u8; 32];
    hk.expand(format!("epoch:1:db-role:{role}").as_bytes(), &mut out)
        .unwrap();
    URL_SAFE_NO_PAD.encode(out)
}

/// A deploy directory: the spec, the runtime root and the image layout. Dropping it stops the run and removes it.
struct Site {
    dir: PathBuf,
}

/// One host: Postgres, CCSD holding every role password through `melt init-host`, and a deploy directory.
struct Host {
    /// First, so the run stops while Postgres and CCSD still answer.
    site: Site,
    /// Kept so the cluster lives as long as the host.
    _pg: melt_runtime::testpg::TestPg,
    ccsd: TestCcsd,
    /// The admin's password and each role's, in that order.
    passwords: Vec<String>,
    keys_out: PathBuf,
}

struct Run {
    code: i32,
    text: String,
}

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
    .join("melt-deploy-db")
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

impl Site {
    fn new(tag: &str) -> Site {
        let runs = runs_dir();
        fs::create_dir_all(&runs).unwrap();
        testreap::sweep(&runs, stop_run);
        testreap::guard(&runs);
        let dir = runs.join(format!("{}-{tag}", std::process::id()));
        testreap::remove_tree(&dir);
        for d in ["cache", "layout", "src"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        Site { dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    fn layout(&self) -> PathBuf {
        self.dir.join("layout")
    }

    /// A spec with the probe job and a healthy hello service at `version`, so every run changes a service and the
    /// job runs. `extra` is more YAML lines of the job (four spaces).
    fn spec(&self, release: &str, version: &str, job: &str, extra: &str) -> String {
        let probe: Digest = write_image(&self.layout(), &probe_image()).digest;
        let hello: Digest = write_image(&self.layout(), &hello_image(version)).digest;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!(
            "release: {release}\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt-deploy-test\njobs:\n  - name: {job}\n    image: probe@{probe}\n    layout: {layout}\n    volumes: {{out: /out}}\n    timeout_secs: 60\n{extra}services:\n  - name: web\n    image: hello@{hello}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
            root = self.root().display(),
            layout = self.layout().display(),
        )
    }

    fn deploy(&self, spec: &str) -> Run {
        let file = self.dir.join("src/deploy.yaml");
        fs::write(&file, spec).unwrap();
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .arg(&file)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        Run {
            code: out.status.code().unwrap(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn out(&self, job: &str, name: &str) -> Vec<u8> {
        fs::read(self.root().join("volumes").join(job).join("out").join(name)).unwrap_or_default()
    }
}

impl std::ops::Deref for Host {
    type Target = Site;
    fn deref(&self) -> &Site {
        &self.site
    }
}

impl Host {
    /// CCSD's policy lets this UID reach `/melt/db/app_rw` and the admin's `/melt/db/postgres`, and no other role.
    /// The admin's password is imported by the administrator first, and `melt init-host` reaches Postgres only
    /// through the admin role's brokers, one per database, with nothing on standard input.
    fn new(tag: &str) -> Host {
        let site = Site::new(tag);
        let dir = site.dir.clone();
        let pg = melt_runtime::testpg::start();
        let upstream = format!("{}:{}", pg.host, pg.port).parse().unwrap();
        let ccsd = TestCcsd::start(upstream, &["/melt/db/app_rw", "/melt/db/postgres"]);
        ccsd.import("/melt/db/postgres", &pg.password);
        let admin_brokers = ccsd.admin_brokers(
            "/melt/db/postgres",
            "postgres",
            &[
                "postgres",
                "superfield_app",
                "superfield_analytics",
                "superfield_audit",
            ],
        );
        let keys_out = dir.join("host");
        let mut init = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("init-host")
            .args(admin_brokers.args())
            .arg("--out")
            .arg(&keys_out)
            .arg("--ccsd-socket")
            .arg(&ccsd.socket)
            .args(["--owner-uid", &me().to_string(), "--generate"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Standard input stays empty: init-host reads no admin password.
        drop(init.stdin.take());
        let out = init.wait_with_output().unwrap();
        drop(admin_brokers);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "init-host: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let phrase = text.lines().last().unwrap().to_string();
        let mut passwords = vec![pg.password.clone()];
        for (role, db) in ROLES {
            let pw = role_password(&phrase, role);
            // The recomputed password is the real one: it logs in, directly, as the role.
            melt_pg::Connection::connect(&melt_pg::ConnectOptions {
                host: pg.host.into(),
                port: pg.port,
                user: role.into(),
                password: melt_core::Redacted::new(pw.clone()),
                database: db.into(),
                timeout: Some(std::time::Duration::from_secs(30)),
                statement_timeout: None,
            })
            .unwrap_or_else(|e| panic!("{role} with the derived password: {e}"));
            passwords.push(pw);
        }
        Host {
            site,
            _pg: pg,
            ccsd,
            passwords,
            keys_out,
        }
    }

    /// A broker for `role` on a fresh endpoint, reading `path`, under a session bound for `session_path`.
    fn broker(&self, tag: &str, session_path: &str, path: &str, role: &str, db: &str) -> Dir {
        let endpoint = Dir::new(tag);
        let mut incarnation = [0u8; 16];
        getrandom::fill(&mut incarnation).unwrap();
        let session = self.ccsd.session(session_path, incarnation);
        self.ccsd.broker(
            &endpoint.0,
            SOCKET,
            (session, incarnation),
            (path, role, db),
        );
        endpoint
    }

    /// The passwords `bytes` holds, by index into `passwords`.
    fn leaks(&self, bytes: &[u8]) -> Vec<usize> {
        self.passwords
            .iter()
            .enumerate()
            .filter(|(_, pw)| bytes.windows(pw.len()).any(|w| w == pw.as_bytes()))
            .map(|(i, _)| i)
            .collect()
    }

    /// Every file under the deploy's runtime root, CCSD's store, the init-host output and an endpoint that holds a
    /// password.
    fn files_with_a_password(&self, endpoints: &[&Path]) -> Vec<PathBuf> {
        let mut dirs: Vec<&Path> = vec![&self.dir, &self.ccsd.store.0, &self.keys_out];
        dirs.extend(endpoints);
        let mut out = Vec::new();
        for pw in &self.passwords {
            for d in &dirs {
                out.extend(files_holding(d, pw.as_bytes()));
            }
        }
        out
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        stop_run(&self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

fn database(role: &str, db: &str, endpoint: &Path) -> String {
    format!(
        "    database: {{role: {role}, name: {db}, endpoint: {}, socket: {SOCKET}}}\n",
        endpoint.display()
    )
}

/// Criteria 2 and 4: by default the workload gets its own broker endpoint, connects as its role with a password
/// only CCSD and the broker held, and nothing it can see holds a password: not its environment, not a file under
/// its mounts, not a file the deploy, init-host or CCSD wrote.
#[test]
fn a_workload_connects_through_its_ccsd_broker_and_no_env_mount_or_file_holds_a_password() {
    let h = Host::new("ok");
    let ep = h.broker(
        "app",
        "/melt/db/app_rw",
        "/melt/db/app_rw",
        "app_rw",
        "superfield_app",
    );
    let scan = format!("    env: {{PROBE_SCAN: '{}'}}\n", ep.0.display());
    let spec = h.spec(
        "r1",
        "v1",
        "probe",
        &format!("{scan}{}", database("app_rw", "superfield_app", &ep.0)),
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("job probe: done"), "{}", run.text);
    assert_eq!(
        String::from_utf8_lossy(&h.out("probe", "result")),
        "user=app_rw"
    );
    let seen = h.out("probe", "seen");
    let seen_text = String::from_utf8_lossy(&seen);
    // The probe saw its settings, and its endpoint's socket, which is not a file.
    assert!(
        seen_text.contains("env MELT_DB_CREDENTIALS=ccsd-broker"),
        "{seen_text}"
    );
    assert!(
        seen_text.contains(&format!("env MELT_DB_HOST={}", ep.0.display())),
        "{seen_text}"
    );
    assert!(!seen_text.contains("MELT_DB_PASSWORD"), "{seen_text}");
    assert_eq!(h.leaks(&seen), Vec::<usize>::new(), "{seen_text}");
    assert_eq!(h.files_with_a_password(&[&ep.0]), Vec::<PathBuf>::new());
    // No secrets directory was made for it.
    assert!(!h.root().join("secrets/probe").exists());
}

/// The deploy guide `melt new` writes has an ordinary user put their own `uid:gid` on each `user:` line (feature
/// `ccsd-hand-bound-db-session-renewal`). `melt deploy` gives a workload's volumes and secrets to that user, which only
/// root can do for another one. As the deployer's own user the job runs and its login is admitted.
#[test]
fn an_ordinary_deployer_can_give_a_workloads_files_only_to_its_own_user() {
    // SAFETY: getgid has no preconditions.
    let own = format!("{}:{}", me(), unsafe { libc::getgid() });
    assert_ne!(me(), 65532);
    let h = Host::new("user");
    let ep = h.broker(
        "user",
        "/melt/db/app_rw",
        "/melt/db/app_rw",
        "app_rw",
        "superfield_app",
    );
    let spec = |release: &str, user: &str| {
        let user = format!("    user: '{user}'\n");
        let database = database("app_rw", "superfield_app", &ep.0);
        h.spec(release, "v1", "probe", &format!("{user}{database}"))
    };
    // The user the scaffold's spec names.
    let run = h.deploy(&spec("r1", "65532:65532"));
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("cannot give") && run.text.contains("to 65532"),
        "{}",
        run.text
    );
    let run = h.deploy(&spec("r2", &own));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(
        String::from_utf8_lossy(&h.out("probe", "result")),
        "user=app_rw"
    );
}

/// A workload whose CCSD policy names another role gets no connection: core refuses the broker the password.
#[test]
fn a_workload_whose_policy_names_another_role_is_refused() {
    let h = Host::new("other");
    // CCSD's policy names /melt/db/app_rw only. This broker serves analytics_w, under the one session there is.
    let ep = h.broker(
        "other",
        "/melt/db/app_rw",
        "/melt/db/analytics_w",
        "analytics_w",
        "superfield_analytics",
    );
    let spec = h.spec(
        "r1",
        "v1",
        "probe",
        &database("analytics_w", "superfield_analytics", &ep.0),
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("job probe ended with Code(3)"),
        "{}",
        run.text
    );
    let result = String::from_utf8_lossy(&h.out("probe", "result")).into_owned();
    assert!(result.starts_with("error="), "{result}");
    assert!(!result.contains("asked for a password"), "{result}");
    assert_eq!(h.leaks(result.as_bytes()), Vec::<usize>::new());
    // Positive control: the same probe through app_rw's broker connects, so the refusal is the policy's.
    let ok = h.broker(
        "ctl",
        "/melt/db/app_rw",
        "/melt/db/app_rw",
        "app_rw",
        "superfield_app",
    );
    let spec = h.spec(
        "r2",
        "v2",
        "probe",
        &database("app_rw", "superfield_app", &ok.0),
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(
        String::from_utf8_lossy(&h.out("probe", "result")),
        "user=app_rw"
    );
}

/// Defeat run: mount the password file again, as the scaffold did before this feature, and the same no-secret scan
/// fails. The scan is not blind.
#[test]
fn defeat_run_mounting_the_password_file_again_fails_the_no_secret_scan() {
    let h = Host::new("defeat");
    let ep = h.broker(
        "def",
        "/melt/db/app_rw",
        "/melt/db/app_rw",
        "app_rw",
        "superfield_app",
    );
    let file = h.dir.join("src").join("app_rw.password");
    fs::write(&file, &h.passwords[1]).unwrap();
    let extra = format!(
        "    env: {{PROBE_SCAN: '{}:/run/secrets'}}\n    secrets: {{db-pass: {}}}\n{}",
        ep.0.display(),
        file.display(),
        database("app_rw", "superfield_app", &ep.0)
    );
    let run = h.deploy(&h.spec("r1", "v1", "probe", &extra));
    assert_eq!(run.code, 0, "{}", run.text);
    let seen = h.out("probe", "seen");
    assert_eq!(
        h.leaks(&seen),
        [1],
        "the scan missed the mounted password file"
    );
    assert!(
        !h.files_with_a_password(&[&ep.0]).is_empty(),
        "the file scan missed the deploy's copy of the password"
    );
}

// ---- one broker per role (melt-deploy-multiple-database-brokers) ---------------------------------------------------

/// A `databases` list: app_rw on the app database with the plain keys, audit_w on the audit database under `AUDIT_`.
fn databases(app: &Path, app_socket: u16, audit: &Path, audit_socket: u16) -> String {
    format!(
        "    databases:\n      - {{role: app_rw, name: superfield_app, endpoint: {}, socket: {app_socket}}}\n      - {{role: audit_w, name: superfield_audit, endpoint: {}, socket: {audit_socket}, env_prefix: AUDIT_}}\n",
        app.display(),
        audit.display()
    )
}

/// The probe's environment, from `/out/seen`, as the keys under `prefix` with the prefix taken off: what a workload
/// hands `melt_pg::ConnectOptions::from_config`.
fn config_under(seen: &str, prefix: &str) -> melt_core::Config {
    melt_core::Config::from_pairs(seen.lines().filter_map(|l| {
        let (k, v) = l.strip_prefix("env ")?.split_once('=')?;
        let k = k.strip_prefix(prefix)?;
        melt_pg::CONFIG_KEYS
            .contains(&k)
            .then(|| (k.to_string(), v.to_string()))
    }))
}

/// Criteria 1 to 3 with the shared broker helper: one workload writes as app_rw on the app database and as audit_w
/// on the audit database, through two CCSD brokers, one per role. Each entry's endpoint is mounted, each sets its own
/// keys, `ConnectOptions::from_config` reads each set, and no environment, mount or file holds either password.
#[test]
fn a_workload_reaches_two_databases_as_two_roles_through_two_brokers_with_no_password_anywhere() {
    let app = BrokeredPg::start("app_rw", "superfield_app");
    let audit = BrokeredPg::start("audit_w", "superfield_audit");
    let site = Site::new("two");
    let extra = format!(
        "    env: {{PROBE_SCAN: '{}:{}', PROBE_PREFIXES: AUDIT_}}\n{}",
        app.endpoint().display(),
        audit.endpoint().display(),
        databases(
            app.endpoint(),
            BROKERED_PG_SOCKET,
            audit.endpoint(),
            BROKERED_PG_SOCKET
        )
    );
    let run = site.deploy(&site.spec("r1", "v1", "probe", &extra));
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("job probe: done"), "{}", run.text);
    // The deployed workload connected through each broker as its role, with no password.
    assert_eq!(
        String::from_utf8_lossy(&site.out("probe", "result")),
        "user=app_rw"
    );
    assert_eq!(
        String::from_utf8_lossy(&site.out("probe", "result-AUDIT_")),
        "user=audit_w"
    );
    let seen = site.out("probe", "seen");
    let seen_text = String::from_utf8_lossy(&seen).into_owned();
    assert!(
        seen_text.contains(&format!(
            "env AUDIT_MELT_DB_HOST={}",
            audit.endpoint().display()
        )),
        "{seen_text}"
    );
    assert!(!seen_text.contains("PASSWORD"), "{seen_text}");
    for b in [&app, &audit] {
        assert!(!b.holds_password(&seen), "{}: {seen_text}", b.role());
        for d in [
            &site.dir,
            app.endpoint(),
            audit.endpoint(),
            app.store(),
            audit.store(),
        ] {
            assert_eq!(
                b.files_holding_password(d),
                Vec::<PathBuf>::new(),
                "{}",
                b.role()
            );
        }
        // Core decided the workload's connection.
        assert!(
            b.db_connects().0 >= 1,
            "{}: {:?}",
            b.role(),
            b.db_connects()
        );
    }
    // The keys under each prefix are the ones ConnectOptions::from_config reads, and they reach that role's database.
    for (prefix, b) in [("", &app), ("AUDIT_", &audit)] {
        let opts = melt_pg::ConnectOptions::from_config(&config_under(&seen_text, prefix)).unwrap();
        assert_eq!(opts.password.expose(), "");
        let mut c = melt_pg::Connection::connect(&opts).unwrap_or_else(|e| panic!("{prefix}: {e}"));
        let r = c
            .query("select current_user, current_database()", &[])
            .unwrap();
        assert_eq!(
            (r.rows[0][0].as_deref(), r.rows[0][1].as_deref()),
            (Some(b.role()), Some(b.database()))
        );
    }
}

/// Defeat run, criterion 2: a second workload that names the endpoint of the first one's second entry is refused by
/// name, before any change.
#[test]
fn defeat_run_a_second_workload_naming_the_same_endpoint_is_refused_by_name() {
    let app = BrokeredPg::start("app_rw", "superfield_app");
    let audit = BrokeredPg::start("audit_w", "superfield_audit");
    let site = Site::new("shared");
    let extra = databases(
        app.endpoint(),
        BROKERED_PG_SOCKET,
        audit.endpoint(),
        BROKERED_PG_SOCKET,
    );
    // The hello service is the spec's last entry, so a line at its indent is its own.
    let spec = format!(
        "{}    database: {{role: audit_w, name: superfield_audit, endpoint: {}, socket: {BROKERED_PG_SOCKET}}}\n",
        site.spec("r1", "v1", "probe", &extra),
        audit.endpoint().display()
    );
    let run = site.deploy(&spec);
    assert_eq!(run.code, 2, "{}", run.text);
    assert!(
        run.text.contains(&format!(
            "probe and web name the same database endpoint {}/.s.PGSQL.{BROKERED_PG_SOCKET}",
            audit.endpoint().display()
        )),
        "{}",
        run.text
    );
    assert!(site.out("probe", "result").is_empty(), "the probe ran");
}

/// Defeat run, criterion 2: a missing listener on the second endpoint is refused by name before any change. The
/// first endpoint is a real broker, so only the second is at fault.
#[test]
fn defeat_run_a_missing_listener_on_the_second_endpoint_is_refused_before_any_change() {
    let app = BrokeredPg::start("app_rw", "superfield_app");
    let empty = Dir::new("noaudit");
    let site = Site::new("nolisten");
    let extra = databases(
        app.endpoint(),
        BROKERED_PG_SOCKET,
        &empty.0,
        BROKERED_PG_SOCKET,
    );
    let run = site.deploy(&site.spec("r1", "v1", "probe", &extra));
    assert_eq!(run.code, 2, "{}", run.text);
    assert!(
        run.text.contains(&format!(
            "job probe: no CCSD Postgres broker listens at {}/.s.PGSQL.{BROKERED_PG_SOCKET}. Start ccsd-pg-broker for role audit_w",
            empty.0.display()
        )),
        "{}",
        run.text
    );
    assert!(run.text.contains("so nothing was changed"), "{}", run.text);
    assert!(site.out("probe", "result").is_empty(), "the probe ran");
    assert!(
        !run.text.contains(&app.endpoint().display().to_string()),
        "the first endpoint was refused too: {}",
        run.text
    );
}
