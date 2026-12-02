//! The CCSD stage of `melt dev`: its golden policies and refusals, which start no process, and its setup, renewal,
//! password scan and teardown against the real `ccsd`, `ccsd-ctl` and `ccsd-pg-broker`, built with
//! `cargo build -p ccsd-core --bins` into this test's target dir, and a real Postgres (`melt_runtime::testpg`). No
//! fastenv server runs here (`fastenv` is `None`). Advisory developer-host or CI-image evidence, never
//! protected-runner proof.

use super::*;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicUsize;
use std::sync::OnceLock;

use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg;

// ---- the hooks the stage calls in a test build ---------------------------------------------------

thread_local! {
    /// The lines the stage said on this thread.
    static SAID: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The admin password, read before the stage zeroizes it.
    static PASSWORD: RefCell<Option<Zeroizing<Vec<u8>>>> = const { RefCell::new(None) };
    /// The defeat of the password scan: the stage also writes the password to `<root>/leak`.
    static LEAK: Cell<bool> = const { Cell::new(false) };
    /// Each program the stage started, with its arguments and environment.
    static SPAWNED: RefCell<Vec<Spawned>> = const { RefCell::new(Vec::new()) };
    /// The `PATH` the stage finds its programs on, when a test sets one.
    static SEARCH: RefCell<Option<OsString>> = const { RefCell::new(None) };
}

/// One program the stage started: its name, and every byte of its arguments and environment, as it was given them
/// and as `/proc` shows them right after it started.
#[derive(Clone)]
struct Spawned {
    program: String,
    given: Vec<u8>,
    cmdline: Vec<u8>,
    environ: Vec<u8>,
}

pub(super) fn said(line: &str) {
    SAID.with(|s| s.borrow_mut().push(line.to_owned()));
}

pub(super) fn password_made(root: &Path, password: &[u8]) {
    PASSWORD.with(|p| *p.borrow_mut() = Some(Zeroizing::new(password.to_vec())));
    if LEAK.with(Cell::get) {
        fs::write(root.join("leak"), password).expect("write the leak");
    }
}

pub(super) fn spawned(cmd: &Command, pid: u32) {
    let mut given = cmd.get_program().as_encoded_bytes().to_vec();
    for word in cmd.get_args() {
        given.push(0);
        given.extend(word.as_encoded_bytes());
    }
    for (key, value) in cmd.get_envs() {
        given.push(0);
        given.extend(key.as_encoded_bytes());
        given.push(b'=');
        given.extend(value.unwrap_or_default().as_encoded_bytes());
    }
    let program = Path::new(cmd.get_program())
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let proc = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
    SPAWNED.with(|s| {
        s.borrow_mut().push(Spawned {
            program,
            given,
            cmdline: proc("cmdline"),
            environ: proc("environ"),
        })
    });
}

/// The `PATH` of a test's stage: the one it set, else the built CCSD programs' directory.
pub(super) fn search_path() -> OsString {
    SEARCH
        .with(|s| s.borrow().clone())
        .unwrap_or_else(|| ccsd_bins().into())
}

/// `ccsd`, `ccsd-ctl` and `ccsd-pg-broker`, built once into the target directory this test binary is in.
pub(crate) fn ccsd_bins() -> &'static Path {
    static BINS: OnceLock<PathBuf> = OnceLock::new();
    BINS.get_or_init(|| {
        // `<target>/<profile>/deps/melt-<hash>`.
        let exe = std::env::current_exe().expect("this test binary");
        let target = exe.ancestors().nth(3).expect("a target directory");
        let status = Command::new(env!("CARGO"))
            .args(["build", "-q", "-p", "ccsd-core", "--bins", "--target-dir"])
            .arg(target)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .expect("run cargo build for the ccsd programs");
        assert!(status.success(), "cargo build -p ccsd-core --bins failed");
        let bins = target.join("debug");
        for program in PROGRAMS {
            assert!(bins.join(program).is_file(), "no {program} was built");
        }
        bins
    })
}

// ---- fixtures ------------------------------------------------------------------------------------

/// The database port of the golden policies. No test connects to it.
const GOLDEN_PORT: u16 = 6543;
const STORE: &str = "000102030405060708090a0b0c0d0e0f";
const ADMIN_PATH: &str = "/melt/db/postgres";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dev_ccsd")
}

fn fixture(name: &str) -> String {
    let path = fixtures().join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn filled(text: &str, root: &Path, port: u16) -> Spec {
    let text = text
        .replace("@ROOT@", &root.display().to_string())
        .replace("@PG@", &port.to_string());
    Spec::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

fn spec(name: &str, root: &Path, port: u16) -> Spec {
    filled(&fixture(name), root, port)
}

/// A dev run's root under `$HOME/tmp`, short enough for the sockets under it, removed on drop.
struct Root(PathBuf);

impl Root {
    fn new() -> Root {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = home
            .join("tmp")
            .join(format!("mdc{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        make_dir(&dir).unwrap();
        Root(dir)
    }

    fn entries(&self, under: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join(under))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

/// Every live `ccsd` or `ccsd-pg-broker` whose arguments name a path under `root`.
fn ccsd_processes(root: &Path) -> Vec<(u32, String)> {
    // With the slash, so the root `a-1` never takes the processes of `a-11`.
    let under = format!("{}/", root.display());
    pids()
        .filter_map(|pid| {
            let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let line = String::from_utf8_lossy(&raw);
            let program = line.split('\0').next()?.rsplit('/').next()?;
            (["ccsd", "ccsd-pg-broker"].contains(&program) && line.contains(&under))
                .then(|| (pid, line.replace('\0', " ")))
        })
        .collect()
}

fn lines() -> Vec<String> {
    SAID.with(|s| s.borrow().clone())
}

/// The store id of the `ccsd ready` line.
fn ready_store_id() -> String {
    let lines = lines();
    let id = lines
        .iter()
        .find_map(|l| l.strip_prefix("ccsd ready store_id="))
        .unwrap_or_else(|| panic!("no ready line in {lines:?}"));
    assert!(
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{id:?}"
    );
    id.to_owned()
}

fn applied_epoch_one() -> bool {
    lines()
        .iter()
        .any(|l| l.starts_with("applied policy epoch 1, sha256 "))
}

fn stand(spec: &Spec, root: &Path) -> CcsdGuard {
    SAID.with(|s| s.borrow_mut().clear());
    setup(spec, root, me(), None)
        .unwrap_or_else(|e| panic!("{e}"))
        .expect("the spec names a CCSD socket")
}

fn refusal(result: Result<Option<CcsdGuard>, DevCcsdError>) -> String {
    match result {
        Err(DevCcsdError::Refused(why)) => why,
        Err(e) => panic!("not a refusal: {e}"),
        Ok(guard) => panic!("not refused: a stage stands: {}", guard.is_some()),
    }
}

// ---- the policy ----------------------------------------------------------------------------------

/// `value` with every object's keys sorted, as one text.
fn normalised(value: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> =
                    map.iter().map(|(k, v)| (k, sorted(v))).collect();
                json!(ordered)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&sorted(value)).expect("plain data")
}

#[test]
fn policy_for_golden() {
    // A UID that is not this process's, so a rule that took the process's own UID shows.
    const UID: u32 = 4242;
    let root = Path::new("/srv/dev");
    for name in ["admin-only", "full"] {
        let spec = spec(&format!("{name}.yaml"), root, GOLDEN_PORT);
        let got = policy_for(&spec, STORE, UID).expect("a policy");
        // `@ME@` is the parser's default `owner_uid` of a pg_rotation entry: the UID that runs melt.
        let golden = fixture(&format!("{name}.policy.json"))
            .replace("\"@UID@\"", &UID.to_string())
            .replace("\"@ME@\"", &me().to_string());
        let golden: Value = serde_json::from_str(&golden).expect("the golden parses");
        assert_eq!(normalised(&got), normalised(&golden), "{name}");
        assert_eq!(got["mode"], "development", "{name}");
    }
    assert_eq!(
        policy_for(&spec("no-ccsd.yaml", root, GOLDEN_PORT), STORE, UID),
        None
    );
    // With no pg health check the admin role is the pg_rotation's `admin.role`, so an entry of that role is no
    // `melt-db` path.
    let text = fixture("upstream-mismatch.yaml")
        .replace("127.0.0.1:1\"", "127.0.0.1:@PG@\"")
        .replace(
            "health: {kind: pg, port: @PG@, user: postgres, database: postgres, broker: {endpoint: \"@ROOT@/pg/health\", socket: 6551}}",
            "health: {kind: tcp, port: 8080}",
        )
        .replace("role: postgres, endpoint", "role: app_admin, endpoint")
        .replace(
            "database: {role: app_rw, name: app, endpoint: \"@ROOT@/pg/api\", socket: 6571}",
            "databases:\n      - {role: app_rw, name: app, endpoint: \"@ROOT@/pg/api\", socket: 6571}\n      - {role: app_admin, name: admin, endpoint: \"@ROOT@/pg/admin\", socket: 6572, env_prefix: ADMIN_}",
        );
    let spec = filled(&text, root, GOLDEN_PORT);
    assert_eq!(admin_role(&spec), "app_admin");
    let policy = policy_for(&spec, STORE, UID).expect("a policy");
    let ids: Vec<&str> = policy["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "melt-admin",
            "melt-db-bootstrap",
            "melt-rotation-app_rw",
            "melt-rotate-app_rw"
        ]
    );
}

#[test]
fn refuses_team_policy_file() {
    let root = Root::new();
    let spec = spec("admin-only.yaml", &root.0, GOLDEN_PORT);
    let file = fixtures().join("team-policy.json");
    let why = refusal(setup_with(&spec, &root.0, me(), None, Some(&file)));
    assert!(
        why.starts_with("ccsd policy: mode \"team\" is refused"),
        "{why}"
    );
    assert_eq!(
        why,
        "ccsd policy: mode \"team\" is refused; a dev run applies only a development policy (ccsd ADR 0012)"
    );
    assert!(ccsd_processes(&root.0).is_empty(), "a ccsd was started");
    assert!(!root.0.join("ccsd").exists(), "<root>/ccsd was made");
    // A file with no mode, and one that names development, pass that refusal.
    for mode in ["", "\"mode\": \"development\", "] {
        let file = root.0.join("policy.json");
        fs::write(&file, format!("{{{mode}\"rules\": []}}")).unwrap();
        assert!(read_policy(&file).is_ok(), "{mode}");
    }
}

#[test]
fn refusals() {
    // No program is found, so a fixture that passed every refusal would start nothing and say so.
    SEARCH.with(|s| *s.borrow_mut() = Some(OsString::new()));
    let refused_with = |root: &Root, spec: &Spec, cause: &[&str]| {
        let before = root.entries("");
        let why = refusal(setup(spec, &root.0, me(), None));
        for part in cause {
            assert!(why.contains(part), "{part:?} is not in {why:?}");
        }
        assert_eq!(root.entries(""), before, "{why}: the root changed");
        assert!(ccsd_processes(&root.0).is_empty(), "{why}");
        why
    };
    for (name, cause) in [
        (
            "root-outside.yaml",
            ["runtime root /srv/melt-outside", "is not under"],
        ),
        (
            "socket-outside.yaml",
            ["CCSD socket /srv/melt-outside/ccsd.sock", "is not under"],
        ),
        (
            "two-sockets.yaml",
            ["more than one CCSD socket", "other.sock"],
        ),
        (
            "no-destination.yaml",
            ["no job has scram_verifier with a destination", "ccsd:"],
        ),
        (
            "upstream-mismatch.yaml",
            [
                "pg_rotation app_rw: upstream 127.0.0.1:1 differs",
                "from the scram_verifier destination 127.0.0.1:6543",
            ],
        ),
        (
            "env-lower-security.yaml",
            [
                "api: database credentials ccsd-env-lower-security",
                "is refused",
            ],
        ),
        (
            "admin-role-mismatch.yaml",
            ["the admin role is not one name", "app_admin and postgres"],
        ),
    ] {
        let root = Root::new();
        let spec = spec(name, &root.0, GOLDEN_PORT);
        refused_with(&root, &spec, &cause);
        assert!(!root.0.join("ccsd").exists(), "{name} made <root>/ccsd");
    }

    // An existing store.
    let root = Root::new();
    let admin = spec("admin-only.yaml", &root.0, GOLDEN_PORT);
    make_dir(&root.0.join("ccsd/store")).unwrap();
    refused_with(&root, &admin, &["ccsd/store exists already"]);
    assert_eq!(root.entries("ccsd"), ["store"]);
    assert!(root.entries("ccsd/store").is_empty());

    // A socket another listener serves.
    let root = Root::new();
    let admin = spec("admin-only.yaml", &root.0, GOLDEN_PORT);
    let listener = UnixListener::bind(root.0.join("ccsd.sock")).unwrap();
    refused_with(
        &root,
        &admin,
        &["another process already answers on the CCSD socket"],
    );
    assert!(!root.0.join("ccsd").exists());
    drop(listener);
    // With the listener gone, and a stale socket file left, only the missing programs are left to refuse.
    let why = refused_with(&root, &admin, &["ccsd: ccsd is not on PATH"]);
    assert!(!root.0.join("ccsd").exists(), "{why}");

    // The refusals the stage adds: a socket reached through a symlink, a broker endpoint outside the root, one
    // admin endpoint named for two databases, and two scram_verifier jobs that disagree.
    let root = Root::new();
    let text = fixture("admin-only.yaml");
    std::os::unix::fs::symlink("/srv/melt-outside", root.0.join("away")).unwrap();
    let linked = filled(
        &text.replace("@ROOT@/ccsd.sock", "@ROOT@/away/ccsd.sock"),
        &root.0,
        GOLDEN_PORT,
    );
    refused_with(&root, &linked, &["the CCSD socket", "is not under"]);
    let outside = filled(
        &text.replace("@ROOT@/pg/health", "/srv/melt-outside/pg"),
        &root.0,
        GOLDEN_PORT,
    );
    refused_with(
        &root,
        &outside,
        &["the admin broker endpoint /srv/melt-outside/pg is not under"],
    );
    let two_databases = filled(
        &fixture("full.yaml").replace(
            "name: seed, endpoint: \"@ROOT@/pg/seed\", socket: 6553",
            "name: seed, endpoint: \"@ROOT@/pg/health\", socket: 6551",
        ),
        &root.0,
        GOLDEN_PORT,
    );
    refused_with(
        &root,
        &two_databases,
        &["is named for the databases postgres and seed"],
    );
    let disagree = filled(
        &fixture("two-sockets.yaml").replace(
            "@ROOT@/other.sock\", path: /melt/db/postgres",
            "@ROOT@/ccsd.sock\", path: /melt/db/other",
        ),
        &root.0,
        GOLDEN_PORT,
    );
    refused_with(
        &root,
        &disagree,
        &["job other: its scram_verifier does not name"],
    );

    // A spec with no CCSD fact starts nothing, whatever the host holds.
    let none = spec("no-ccsd.yaml", &root.0, GOLDEN_PORT);
    assert!(setup(&none, &root.0, me(), None).unwrap().is_none());
    assert!(!root.0.join("ccsd").exists());
}

// ---- the real stage ------------------------------------------------------------------------------

/// The vault entries of the run's store, `(path, provider)`, read from its files with CCSD's own code.
fn vault_entries(root: &Path) -> Vec<(String, String)> {
    let store = root.join("ccsd/store");
    let seal = ccsd_core::seal::SoftwareSeal::open(&store.join("kek")).expect("the store's KEK");
    let bytes = ccsd_core::vault::read_file(&store.join("vault.db")).expect("the vault file");
    let (vault, _) = ccsd_core::vault::Vault::decode(&bytes, &seal).expect("a vault");
    vault
        .list()
        .into_iter()
        .map(|e| (e.path, e.provider))
        .collect()
}

fn login(endpoint: &Path, socket: u16, database: &str) -> Result<(), String> {
    Connection::connect(&ConnectOptions {
        host: endpoint.display().to_string(),
        port: socket,
        user: "postgres".into(),
        password: melt_core::Redacted::new(String::new()),
        database: database.into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    })
    .and_then(|mut c| c.batch_execute("select 1").map(|_| ()))
    .map_err(|e| e.to_string())
}

#[test]
fn setup_full() {
    let pg = testpg::start();
    for database in ["app", "seed"] {
        pg.psql(&format!("create database {database}")).unwrap();
    }
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, pg.port);
    let guard = stand(&spec, &root.0);
    let ready = Instant::now();
    ready_store_id();
    assert!(applied_epoch_one(), "{:?}", lines());
    let socket = root.0.join("ccsd.sock");
    let client = || CcsdClient::connect(&socket, CALL_TIMEOUT).expect("connect to ccsd");

    // The vault holds the admin password for the Postgres broker, and no `ccsd-password-hash` entry.
    let entries = vault_entries(&root.0);
    assert_eq!(entries, [(ADMIN_PATH.to_owned(), "melt-pg".to_owned())]);
    assert!(entries.iter().all(|(_, p)| p != "ccsd-password-hash"));

    let (verifier, _) = client()
        .scram_verifier_release(ADMIN_PATH)
        .expect("the verifier");
    assert!(verifier.starts_with("SCRAM-SHA-256$"));

    let refused = client()
        .operator_session_bind(
            me(),
            [1; 16],
            [2; 16],
            [3; 32],
            ADMIN_PATH,
            TIER,
            SESSION_SECS,
            &[SCOPE.to_owned()],
            "127.0.0.1:1",
        )
        .expect_err("another destination is refused")
        .to_string();
    assert!(refused.contains("Policy(Destination)"), "{refused}");

    // The server's admin role takes CCSD's verifier, as initdb would give it. A login with no password is then
    // refused by the server, and succeeds only through a broker, which holds CCSD's password.
    pg.psql(&format!("alter role postgres password '{}'", *verifier))
        .unwrap();
    let brokers = [
        ("health", 6551, "postgres"),
        ("rotadm", 6552, "app"),
        ("seed", 6553, "seed"),
    ];
    assert_eq!(
        guard
            .brokers
            .iter()
            .map(|b| b.socket.clone())
            .collect::<Vec<_>>(),
        brokers.map(|(dir, n, _)| root.0.join(format!("pg/{dir}/.s.PGSQL.{n}"))),
        "one broker per distinct admin endpoint"
    );
    let direct = Connection::connect(&ConnectOptions {
        host: "127.0.0.1".into(),
        port: pg.port,
        user: "postgres".into(),
        password: melt_core::Redacted::new(String::new()),
        database: "postgres".into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    });
    assert!(
        direct.is_err(),
        "the server let a login with no password in"
    );
    // Past the 60 s session, so the renewal of every 20 s is what keeps each broker serving.
    std::thread::sleep(Duration::from_secs(90).saturating_sub(ready.elapsed()));
    assert!(ready.elapsed() >= Duration::from_secs(90));
    for (dir, number, database) in brokers {
        login(&root.0.join("pg").join(dir), number, database)
            .unwrap_or_else(|e| panic!("login through the {dir} broker: {e}"));
    }
    assert!(guard.teardown().is_empty());
    assert!(ccsd_processes(&root.0).is_empty());

    // The other fixture's policy applies too.
    let root = Root::new();
    let admin = filled(&fixture("admin-only.yaml"), &root.0, pg.port);
    let guard = stand(&admin, &root.0);
    assert!(applied_epoch_one(), "{:?}", lines());
    assert!(guard.teardown().is_empty());

    // A `--ccsd-policy` file is applied in place of the derived one, with its store id filled in.
    let root = Root::new();
    let admin = filled(&fixture("admin-only.yaml"), &root.0, pg.port);
    let file = root.0.join("mine.json");
    let mut mine = policy_for(&admin, "STORE_ID", me()).expect("a policy");
    mine.as_object_mut().expect("an object").remove("mode");
    mine["rules"].as_array_mut().expect("rules").push(json!(
        {"id": "mine", "kind": "allow", "actions": ["rotate"], "uids": [me()], "paths": ["/mine"], "tiers": [1]}
    ));
    fs::write(&file, mine.to_string()).unwrap();
    SAID.with(|s| s.borrow_mut().clear());
    let guard = setup_with(&admin, &root.0, me(), None, Some(&file))
        .unwrap_or_else(|e| panic!("{e}"))
        .expect("a stage");
    let applied = fs::read_to_string(root.0.join("ccsd/policy.json")).unwrap();
    assert!(applied.contains("\"mine\""), "{applied}");
    assert!(
        applied.contains(&format!("\"{}\"", ready_store_id())),
        "{applied}"
    );
    assert!(applied_epoch_one(), "{:?}", lines());
    assert!(guard.teardown().is_empty());
}

// ---- the password --------------------------------------------------------------------------------

/// Every live process below this test process.
fn descendants() -> Vec<u32> {
    let parent_of = |pid: u32| -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    let parents: Vec<(u32, u32)> = pids().filter_map(|p| Some((p, parent_of(p)?))).collect();
    let mut found = vec![std::process::id()];
    let mut i = 0;
    while i < found.len() {
        let parent = found[i];
        found.extend(parents.iter().filter(|(_, pp)| *pp == parent).map(|p| p.0));
        i += 1;
    }
    found.split_off(1)
}

fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Where the password shows: a file under the root, the arguments or environment of a child of this process, or of a
/// program the stage started. Fails when a CCSD process of the run cannot be read, so a scan never passes blind.
fn password_scan(root: &Path, password: &[u8]) -> Vec<String> {
    assert!(password.len() >= 32, "no password to look for");
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).expect("a readable directory") {
            let entry = entry.expect("an entry");
            let kind = entry.file_type().expect("a type");
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                files += 1;
                if holds(&fs::read(entry.path()).expect("a readable file"), password) {
                    found.push(format!("file {}", entry.path().display()));
                }
            }
        }
    }
    // The vault, the journal, the policy and the logs at least.
    assert!(files >= 4, "only {files} files under the root");
    let children = descendants();
    for (pid, line) in ccsd_processes(root) {
        assert!(children.contains(&pid), "{pid} is no child: {line}");
        for file in ["cmdline", "environ"] {
            fs::read(format!("/proc/{pid}/{file}"))
                .unwrap_or_else(|e| panic!("cannot read {file} of {line}: {e}"));
        }
    }
    for pid in children {
        for file in ["cmdline", "environ"] {
            // A process that has just ended has neither.
            let bytes = fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
            if holds(&bytes, password) {
                found.push(format!("{file} of process {pid}"));
            }
        }
    }
    for s in SPAWNED.with(|s| s.borrow().clone()) {
        for (what, bytes) in [
            ("arguments and environment", &s.given),
            ("cmdline", &s.cmdline),
            ("environ", &s.environ),
        ] {
            if holds(bytes, password) {
                found.push(format!("{what} of {}", s.program));
            }
        }
    }
    found
}

/// Stand the full spec's stage and scan for its password. No broker needs the database server to run.
fn scanned(leak: bool) -> Vec<String> {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    PASSWORD.with(|p| *p.borrow_mut() = None);
    SPAWNED.with(|s| s.borrow_mut().clear());
    LEAK.with(|l| l.set(leak));
    let guard = stand(&spec, &root.0);
    LEAK.with(|l| l.set(false));
    let password = PASSWORD
        .with(|p| p.borrow_mut().take())
        .expect("the stage made a password");
    // The scan covers ccsd, ccsd-ctl and each broker.
    let mut programs: Vec<String> =
        SPAWNED.with(|s| s.borrow().iter().map(|s| s.program.clone()).collect());
    programs.sort();
    assert_eq!(
        programs,
        [
            "ccsd",
            "ccsd-ctl",
            "ccsd-pg-broker",
            "ccsd-pg-broker",
            "ccsd-pg-broker"
        ]
    );
    assert_eq!(ccsd_processes(&root.0).len(), 4);
    let found = password_scan(&root.0, &password);
    assert!(guard.teardown().is_empty());
    found
}

#[test]
fn no_password_leaks() {
    assert_eq!(scanned(false), Vec::<String>::new());
}

#[test]
fn leak_scan_defeat() {
    let found = scanned(true);
    assert!(
        found.len() == 1 && found[0].starts_with("file ") && found[0].ends_with("/leak"),
        "{found:?}"
    );
}

// ---- teardown ------------------------------------------------------------------------------------

#[test]
fn teardown_removes_everything() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    let guard = stand(&spec, &root.0);
    let running = ccsd_processes(&root.0);
    assert_eq!(running.len(), 4, "ccsd and three brokers: {running:?}");
    let sockets: Vec<PathBuf> = guard.brokers.iter().map(|b| b.socket.clone()).collect();
    assert!(sockets.iter().all(|s| s.exists()), "{sockets:?}");
    // Held open, so the log is read after `<root>/ccsd` is removed.
    let mut log = fs::File::open(root.0.join("ccsd/ccsd.log")).unwrap();
    let started = Instant::now();
    drop(guard);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(30), "the drop took {took:?}");
    let mut text = String::new();
    io::Read::read_to_string(&mut log, &mut text).unwrap();
    assert!(
        text.lines().any(|l| l == "ccsd: store closed cleanly"),
        "{text}"
    );
    assert_eq!(ccsd_processes(&root.0), Vec::<(u32, String)>::new());
    for (pid, line) in running {
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "{line}");
    }
    assert!(!root.0.join("ccsd").exists(), "<root>/ccsd remains");
    for socket in sockets.iter().chain([&root.0.join("ccsd.sock")]) {
        assert!(!socket.exists(), "{} remains", socket.display());
    }
}

#[test]
fn teardown_on_failure() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    // The second admin broker cannot bind: a directory holds its socket's name. The first one starts.
    make_dir(&root.0.join("pg/rotadm/.s.PGSQL.6552")).unwrap();
    SAID.with(|s| s.borrow_mut().clear());
    let error = match setup(&spec, &root.0, me(), None) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("the stage stood"),
    };
    assert!(error.starts_with("admin broker "), "{error}");
    assert!(error.contains("pg/rotadm/.s.PGSQL.6552"), "{error}");
    let lines = lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("started the admin broker ")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("ccsd ready")),
        "{lines:?}"
    );
    assert_eq!(ccsd_processes(&root.0), Vec::<(u32, String)>::new());
    assert!(!root.0.join("ccsd").exists(), "<root>/ccsd remains");
}

// ---- the docs ------------------------------------------------------------------------------------

#[test]
fn docs_name_the_stage() {
    let read = |path: &str| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    let guide = read("templates/deploy-guide.md");
    assert!(guide.lines().filter(|l| l.contains("melt dev up")).count() >= 1);
    let design = read("../../docs/design/deploy.md");
    assert!(
        design
            .lines()
            .filter(|l| l.contains("<root>/ccsd/store"))
            .count()
            >= 1
    );
}
