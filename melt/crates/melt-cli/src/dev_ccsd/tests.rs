//! The CCSD stage of `melt dev`: its golden policies and refusals, which start no process, and its setup, renewal,
//! password scan and teardown against the real `melt` program as `melt cred core`, `ctl`, `pg-broker` and
//! `seal-service`, built with cargo into this test's target dir ([`melt_program`]), and a real Postgres
//! (`melt_runtime::testpg`). No fastenv server runs here (`fastenv` is `None`). Advisory developer-host or CI-image evidence, never
//! protected-runner proof.

use super::*;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicUsize;
use std::sync::OnceLock;

use argon2::{Argon2, PasswordHash, PasswordVerifier};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg;

// ---- the hooks the stage calls in a test build ---------------------------------------------------

thread_local! {
    /// The lines the stage said on this thread.
    static SAID: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The admin password, read before the stage zeroizes it.
    static PASSWORD: RefCell<Option<Zeroizing<Vec<u8>>>> = const { RefCell::new(None) };
    /// The defeat of the password scan: the stage also writes the password to `<root>/leak`, and the first
    /// administrator's to `<root>/leak-first-admin`.
    static LEAK: Cell<bool> = const { Cell::new(false) };
    /// Each program the stage started, with its arguments and environment.
    static SPAWNED: RefCell<Vec<Spawned>> = const { RefCell::new(Vec::new()) };
}

/// One program the stage started: its executable, and every byte of its arguments and environment, as it was given
/// them and as `/proc` shows them right after it started.
#[derive(Clone)]
struct Spawned {
    /// `None` when it had ended already.
    exe: Option<PathBuf>,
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

pub(super) fn first_admin_held(root: &Path, password: &[u8]) {
    if LEAK.with(Cell::get) {
        fs::write(root.join("leak-first-admin"), password).expect("write the leak");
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
    let proc = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
    SPAWNED.with(|s| {
        s.borrow_mut().push(Spawned {
            exe: fs::read_link(format!("/proc/{pid}/exe")).ok(),
            given,
            cmdline: proc("cmdline"),
            environ: proc("environ"),
        })
    });
}

/// The variable that names a built `melt` to a test this test binary runs again in a process of its own.
const MELT_VAR: &str = "MELT_TEST_DEV_CCSD_MELT";

/// The target directory this test binary is in.
fn target_dir() -> PathBuf {
    // `<target>/<profile>/deps/melt-<hash>`.
    let exe = std::env::current_exe().expect("this test binary");
    exe.ancestors()
        .nth(3)
        .expect("a target directory")
        .to_path_buf()
}

/// Where [`melt_program`] is.
fn melt_path() -> PathBuf {
    std::env::var_os(MELT_VAR).map_or_else(
        || target_dir().join("melt-program/debug/melt"),
        PathBuf::from,
    )
}

/// The `melt` program the stage starts, built once with cargo into `<target>/melt-program`. The compiled crates are
/// shared with this test binary's build. The program is not at `<target>/debug/melt`: cargo would replace the one
/// there, which another test may run, whenever the two builds differ in a dependency's features.
pub(super) fn melt_program() -> &'static Path {
    static MELT: OnceLock<PathBuf> = OnceLock::new();
    MELT.get_or_init(|| {
        let melt = melt_path();
        if std::env::var_os(MELT_VAR).is_none() {
            let target = target_dir();
            let status = Command::new(env!("CARGO"))
                .args(["build", "-q", "-p", "melt-cli", "--bin", "melt"])
                .arg("--target-dir")
                .arg(target.join("melt-program"))
                .env("CARGO_BUILD_BUILD_DIR", &target)
                .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .status()
                .expect("run cargo build for the melt program");
            assert!(
                status.success(),
                "cargo build -p melt-cli --bin melt failed"
            );
        }
        assert!(melt.is_file(), "no {}", melt.display());
        melt
    })
}

/// CCSD's own `ccsd`, `ccsd-ctl`, `ccsd-pg-broker` and `ccsd-seal-service`, for the scheduler tests, built once into
/// the target directory this test binary is in. The stage starts none of them.
pub(crate) fn ccsd_bins() -> &'static Path {
    static BINS: OnceLock<PathBuf> = OnceLock::new();
    BINS.get_or_init(|| {
        let target = target_dir();
        let status = Command::new(env!("CARGO"))
            .args(["build", "-q", "-p", "ccsd-core", "--bins", "--target-dir"])
            .arg(&target)
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .status()
            .expect("run cargo build for the ccsd programs");
        assert!(status.success(), "cargo build -p ccsd-core --bins failed");
        let bins = target.join("debug");
        for program in ["ccsd", "ccsd-ctl", "ccsd-pg-broker", "ccsd-seal-service"] {
            assert!(bins.join(program).is_file(), "no {program} was built");
        }
        bins
    })
}

/// A real `ccsd-seal-service` from [`ccsd_bins`], for a test `ccsd` started outside the stage: no software seal is
/// left (feature `ccsd-software-seal-retired`, ccsd ADR 0022). Killed on drop.
pub(crate) struct TestSeal {
    child: Child,
    /// `--seal-service SOCKET --seal-service-uid UID --seal-service-key HEX`, for the `ccsd` start.
    pub(crate) flags: Vec<String>,
}

impl TestSeal {
    /// Start the service with its KEK in `dir/seal` and its socket at `dir/seal.sock`.
    pub(crate) fn start(dir: &Path) -> TestSeal {
        let (key_dir, socket, log) = (
            dir.join("seal"),
            dir.join("seal.sock"),
            dir.join("seal.log"),
        );
        let mut child = daemon(
            Command::new(ccsd_bins().join("ccsd-seal-service")),
            &[
                OsStr::new("--dir"),
                key_dir.as_os_str(),
                OsStr::new("--socket"),
                socket.as_os_str(),
            ],
            &log,
            Some(libc::SIGKILL),
        )
        .expect("start ccsd-seal-service");
        let text = match wait_line(
            &mut child,
            &log,
            "ccsd-seal-service: listening on ",
            START_WAIT,
        ) {
            Ok(t) => t,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ccsd-seal-service did not listen: {e}");
            }
        };
        let key = text
            .lines()
            .find_map(|l| l.strip_prefix(SEAL_KEY_LINE))
            .map(|k| k.trim().to_owned())
            .unwrap_or_else(|| panic!("no public key line: {text}"));
        let uid = me().to_string();
        TestSeal {
            child,
            flags: vec![
                "--seal-service".into(),
                socket.display().to_string(),
                "--seal-service-uid".into(),
                uid,
                "--seal-service-key".into(),
                key,
            ],
        }
    }
}

impl Drop for TestSeal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- fixtures ------------------------------------------------------------------------------------

/// The database port of the golden policies. No test connects to it.
const GOLDEN_PORT: u16 = 6543;
const STORE: &str = "000102030405060708090a0b0c0d0e0f";
const ADMIN_PATH: &str = "/melt/db/postgres";

fn fixtures() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests/fixtures/dev_ccsd")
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

/// Every live core or broker of the stage whose arguments name a path under `root`.
fn ccsd_processes(root: &Path) -> Vec<(u32, String)> {
    role_processes(root, &["core", "pg-broker"])
}

/// Every live seal service of the stage whose arguments name a path under `root`.
fn seal_processes(root: &Path) -> Vec<(u32, String)> {
    role_processes(root, &["seal-service"])
}

/// Every live `melt cred --no-settings ROLE` of one of `roles` whose arguments name a path under `root`.
fn role_processes(root: &Path, roles: &[&'static str]) -> Vec<(u32, String)> {
    let melt = melt_path().display().to_string();
    let starts: Vec<String> = roles
        .iter()
        .map(|role| format!("{melt}\0{}\0", leading_words(role).join("\0")))
        .collect();
    // With the slash, so the root `a-1` never takes the processes of `a-11`.
    let under = format!("{}/", root.display());
    pids()
        .filter_map(|pid| {
            let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let line = String::from_utf8_lossy(&raw);
            (starts.iter().any(|s| line.starts_with(s)) && line.contains(&under))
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
        let got = policy_for(&spec, STORE, UID, None).expect("a policy");
        // `@ME@` is the parser's default `owner_uid` of a pg_rotation entry: the UID that runs melt.
        let golden = fixture(&format!("{name}.policy.json"))
            .replace("\"@UID@\"", &UID.to_string())
            .replace("\"@ME@\"", &me().to_string());
        let golden: Value = serde_json::from_str(&golden).expect("the golden parses");
        assert_eq!(normalised(&got), normalised(&golden), "{name}");
        assert_eq!(got["mode"], "development", "{name}");
    }
    assert_eq!(
        policy_for(&spec("no-ccsd.yaml", root, GOLDEN_PORT), STORE, UID, None),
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
    let policy = policy_for(&spec, STORE, UID, None).expect("a policy");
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

/// The CCSD path of the first administrator in these tests.
const FIRST_PATH: &str = "/carbonext/admin/first";

/// `--first-admin <FIRST_PATH>=<file>` for a new file in `dir` that holds `lines`.
fn first_admin_arg(dir: &Root, lines: &str) -> String {
    let file = dir.0.join("first.password");
    fs::write(&file, lines).expect("write the password file");
    format!("{FIRST_PATH}={}", file.display())
}

fn first_admin(arg: &str) -> FirstAdmin {
    FirstAdmin::read(arg).unwrap_or_else(|e| panic!("{e}"))
}

/// With `--first-admin` the derived policy gains the rule `melt-first-admin` and nothing else. Without it the policy
/// is the one of the spec.
#[test]
fn policy_for_golden_first_admin() {
    const UID: u32 = 4242;
    let files = Root::new();
    let spec = spec("admin-only.yaml", Path::new("/srv/dev"), GOLDEN_PORT);
    let first = first_admin(&first_admin_arg(&files, "not-in-any-policy\n"));
    for (name, path) in [
        ("admin-only.first-admin", Some(first.path.as_str())),
        ("admin-only", None),
    ] {
        let got = policy_for(&spec, STORE, UID, path).expect("a policy");
        let golden = fixture(&format!("{name}.policy.json")).replace("\"@UID@\"", &UID.to_string());
        let golden: Value = serde_json::from_str(&golden).expect("the golden parses");
        assert_eq!(normalised(&got), normalised(&golden), "{name}");
    }
}

/// The password is the first line of the file, its line ending dropped. Each refusal names what is wrong, and holds no
/// line of the file.
#[test]
fn first_admin_is_the_first_line_of_its_file() {
    let files = Root::new();
    let longest = "x".repeat(MAX_PASSWORD);
    for (lines, password) in [
        ("first line\nsecond line\n", "first line"),
        ("first line\r\n", "first line"),
        ("first line", "first line"),
        (&*format!("{longest}\r\nmore"), longest.as_str()),
    ] {
        let first = first_admin(&first_admin_arg(&files, lines));
        assert_eq!(first.path, FIRST_PATH);
        assert_eq!(first.password.as_slice(), password.as_bytes());
    }
    let refused = |arg: &str| match FirstAdmin::read(arg) {
        Err(DevCcsdError::Refused(why)) => why,
        Err(e) => panic!("not a refusal: {e}"),
        Ok(_) => panic!("{arg} was not refused"),
    };
    let file = files.0.join("first.password");
    let file = file.display();
    for (lines, why) in [
        ("", format!("the first line of {file} is empty")),
        (
            "\nsecret-line\n",
            format!("the first line of {file} is empty"),
        ),
        (
            "\r\nsecret-line\n",
            format!("the first line of {file} is empty"),
        ),
        (
            &*format!("{longest}y\n"),
            format!("the first line of {file} is longer than 4096 bytes"),
        ),
        (
            &*format!("{longest}yyyyyyyy"),
            format!("the first line of {file} is longer than 4096 bytes"),
        ),
    ] {
        assert_eq!(
            refused(&first_admin_arg(&files, lines)),
            format!("ccsd: --first-admin: {why}")
        );
    }
    assert_eq!(
        refused("typed-by-mistake"),
        "ccsd: --first-admin takes <ccsd-path>=<file>, and its value holds no `=`"
    );
    assert_eq!(
        refused(&format!("carbonext={file}")),
        "ccsd: --first-admin: the CCSD path before `=` is not absolute"
    );
    for unread in [files.0.join("absent"), files.0.clone()] {
        let why = refused(&format!("{FIRST_PATH}={}", unread.display()));
        let start = format!("ccsd: --first-admin: cannot read {}: ", unread.display());
        assert!(why.starts_with(&start), "{why}");
    }
}

#[test]
fn refuses_team_policy_file() {
    let root = Root::new();
    let spec = spec("admin-only.yaml", &root.0, GOLDEN_PORT);
    let file = fixtures().join("team-policy.json");
    let why = refusal(setup_with(&spec, &root.0, me(), None, Some(&file), None));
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
    // With the listener gone, and a stale socket file left, nothing is left to refuse, and the check starts nothing.
    let passed = check(&admin, &root.0, None).unwrap_or_else(|e| panic!("{e}"));
    assert!(passed.is_some());
    assert!(!root.0.join("ccsd").exists());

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

/// The vault entries of the run's store, `(path, provider)`, read from its files with CCSD's own code and unsealed by
/// the run's own seal service, which must still run.
fn vault_entries(root: &Path) -> Vec<(String, String)> {
    use ccsd_core::operator_seal::{load_instance, OperatorSeal, SealPeer};
    let store = root.join("ccsd/store");
    let instance = load_instance(&store, false).expect("the store's seal instance");
    let seal = OperatorSeal::connect_peer(&root.join("ccsd/seal.sock"), instance, &SealPeer::own())
        .expect("the run's seal service");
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
    let mut mine = policy_for(&admin, "STORE_ID", me(), None).expect("a policy");
    mine.as_object_mut().expect("an object").remove("mode");
    mine["rules"].as_array_mut().expect("rules").push(json!(
        {"id": "mine", "kind": "allow", "actions": ["rotate"], "uids": [me()], "paths": ["/mine"], "tiers": [1]}
    ));
    fs::write(&file, mine.to_string()).unwrap();
    SAID.with(|s| s.borrow_mut().clear());
    let guard = setup_with(&admin, &root.0, me(), None, Some(&file), None)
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
                found.push(format!("{what} of {}", role_of(&s)));
            }
        }
    }
    found
}

/// Where each password of a stage shows: the admin's and the first administrator's.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    admin: Vec<String>,
    first_admin: Vec<String>,
}

/// Stand the full spec's stage with a first administrator's password, and scan for both passwords. The first
/// administrator's is in a file of the caller, outside the root. No broker needs the database server to run.
fn scanned(leak: bool) -> Found {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    let files = Root::new();
    let planted = Zeroizing::new(random_password().expect("randomness"));
    let first = first_admin(&first_admin_arg(&files, &format!("{}\n", *planted)));
    PASSWORD.with(|p| *p.borrow_mut() = None);
    SPAWNED.with(|s| s.borrow_mut().clear());
    SAID.with(|s| s.borrow_mut().clear());
    LEAK.with(|l| l.set(leak));
    let guard = setup_with(&spec, &root.0, me(), None, None, Some(first))
        .unwrap_or_else(|e| panic!("{e}"))
        .expect("the spec names a CCSD socket");
    LEAK.with(|l| l.set(false));
    let password = PASSWORD
        .with(|p| p.borrow_mut().take())
        .expect("the stage made a password");
    // The scan covers every role.
    let mut roles: Vec<String> = starts().into_iter().map(|(role, _)| role).collect();
    roles.sort();
    assert_eq!(
        roles,
        [
            "core",
            "ctl",
            "pg-broker",
            "pg-broker",
            "pg-broker",
            "seal-service"
        ]
    );
    assert_eq!(ccsd_processes(&root.0).len(), 4);
    // The first administrator's password is in the vault under the hash provider, and the derived policy releases its
    // hash to this UID.
    assert!(
        vault_entries(&root.0).contains(&(FIRST_PATH.to_owned(), "ccsd-password-hash".to_owned()))
    );
    let (phc, _) = CcsdClient::connect(&root.0.join("ccsd.sock"), CALL_TIMEOUT)
        .and_then(|mut client| client.password_hash_release(FIRST_PATH))
        .expect("the hash of the first administrator's password");
    assert!(phc.starts_with("$argon2id$"), "no Argon2id hash");
    let parsed = PasswordHash::new(&phc).expect("a PHC string");
    assert!(Argon2::default()
        .verify_password(planted.as_bytes(), &parsed)
        .is_ok());
    for line in lines() {
        for secret in [password.as_slice(), planted.as_bytes()] {
            assert!(!holds(line.as_bytes(), secret), "a line holds a password");
        }
    }
    let found = Found {
        admin: password_scan(&root.0, &password),
        first_admin: password_scan(&root.0, planted.as_bytes()),
    };
    assert!(guard.teardown().is_empty());
    found
}

/// The arguments one spawned program was given, word by word.
fn words(s: &Spawned) -> Vec<String> {
    s.given
        .split(|b| *b == 0)
        .map(|w| String::from_utf8_lossy(w).into_owned())
        .collect()
}

/// The role a program of the stage was started as, the word after `cred --no-settings`.
fn role_of(s: &Spawned) -> String {
    words(s).get(3).cloned().unwrap_or_default()
}

/// Each program the stage started, in order: its role, and its arguments after the leading words.
fn starts() -> Vec<(String, Vec<String>)> {
    let spawned = SPAWNED.with(|s| s.borrow().clone());
    spawned
        .iter()
        .map(|s| (role_of(s), words(s).split_off(4)))
        .collect()
}

/// The stage as `melt dev` sets it up beside a server: the receipt key first, then the rest.
fn stand_from_the_receipt_key(spec: &Spec, root: &Path) -> CcsdGuard {
    SPAWNED.with(|s| s.borrow_mut().clear());
    receipt_issuer(root).unwrap_or_else(|e| panic!("{e}"));
    stand(spec, root)
}

/// Every process the stage starts is the `melt` program, and its first two arguments are `cred --no-settings`. No
/// broker needs the database server to run.
#[test]
fn the_stage_runs_every_role_as_the_melt_program() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    let guard = stand_from_the_receipt_key(&spec, &root.0);
    let melt = fs::canonicalize(melt_program()).unwrap();
    let spawned: Vec<Spawned> = SPAWNED.with(|s| s.borrow().clone());
    for s in &spawned {
        let words = words(s);
        assert_eq!(
            words[..3],
            [&*melt_program().to_string_lossy(), "cred", "--no-settings"],
            "{words:?}"
        );
        // `ctl` ends by itself, so it may be gone before its executable is read.
        match &s.exe {
            Some(exe) => assert_eq!(*exe, melt, "{words:?}"),
            None => assert_eq!(words[3], "ctl", "{words:?}"),
        }
    }
    assert_eq!(guard.brokers.len(), 3, "one broker per admin endpoint");
    let roles: Vec<String> = spawned.iter().map(role_of).collect();
    assert_eq!(
        roles,
        [
            "ctl",
            "seal-service",
            "core",
            "ctl",
            "pg-broker",
            "pg-broker",
            "pg-broker"
        ]
    );
    assert!(guard.teardown().is_empty());
}

/// With an empty `PATH` nothing is refused and the stage stands. A process has one `PATH`, so this test binary runs
/// the test again in a process of its own.
#[test]
fn the_stage_needs_no_ccsd_program_on_path() {
    if std::env::var_os(MELT_VAR).is_none() {
        let name = "dev_ccsd::tests::the_stage_needs_no_ccsd_program_on_path";
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env_clear()
            .env("HOME", std::env::var_os("HOME").expect("HOME"))
            .env("PATH", "")
            .env(MELT_VAR, melt_program())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{}: {text}",
            out.status
        );
        return;
    }
    assert_eq!(std::env::var_os("PATH"), Some(OsString::new()));
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    assert!(matches!(check(&spec, &root.0, None), Ok(Some(_))));
    let guard = stand(&spec, &root.0);
    ready_store_id();
    assert!(applied_epoch_one(), "{:?}", lines());
    assert_eq!(guard.brokers.len(), 3);
    for broker in &guard.brokers {
        assert!(
            UnixStream::connect(&broker.socket).is_ok(),
            "{}",
            broker.socket.display()
        );
    }
    assert!(guard.teardown().is_empty());
}

/// Each role's arguments, after the leading words, are the ones the stage gave CCSD's own programs before it started
/// the `melt` program (taken from the code at 70f925d3b). The key and the identifiers made in a run are `*`.
#[test]
fn the_argument_lists_are_unchanged() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    let guard = stand_from_the_receipt_key(&spec, &root.0);
    let got: Vec<(String, Vec<String>)> = starts()
        .into_iter()
        .map(|(role, mut args)| {
            for i in 1..args.len() {
                let digits = match args[i - 1].as_str() {
                    "--seal-service-key" => 64,
                    "--session-id" | "--incarnation-id" => 32,
                    _ => continue,
                };
                let hex = args[i].bytes().all(|b| b.is_ascii_hexdigit());
                assert!(hex && args[i].len() == digits, "{}: {args:?}", args[i - 1]);
                args[i] = "*".into();
            }
            (role, args)
        })
        .collect();
    assert!(guard.teardown().is_empty());
    let broker = |dir: &str, number: u16, database: &str| {
        format!(
            "pg-broker --core-socket @ROOT@/ccsd.sock --broker-uid @UID@ --session-id * --incarnation-id * \
             --socket-dir @ROOT@/pg/{dir} --socket-number {number} --upstream 127.0.0.1:6543 --path /melt/db/postgres \
             --database {database} --role postgres --scope connect"
        )
    };
    let fixture = [
        "ctl receipt-key create @ROOT@/ccsd/receipt.key".to_owned(),
        "seal-service --dir @ROOT@/ccsd/seal --socket @ROOT@/ccsd/seal.sock".to_owned(),
        "core --socket @ROOT@/ccsd.sock --allow-uid @UID@ --store @ROOT@/ccsd/store --create-store --admin @UID@ \
         --pg-broker @UID@=melt-pg --seal-service @ROOT@/ccsd/seal.sock --seal-service-uid @UID@ \
         --seal-service-key * --rotation-provider melt-pg"
            .to_owned(),
        "ctl --socket @ROOT@/ccsd.sock policy apply @ROOT@/ccsd/policy.json".to_owned(),
        broker("health", 6551, "postgres"),
        broker("rotadm", 6552, "app"),
        broker("seed", 6553, "seed"),
    ];
    let want: Vec<(String, Vec<String>)> = fixture
        .iter()
        .map(|line| {
            let line = line
                .replace("@ROOT@", &root.0.display().to_string())
                .replace("@UID@", &me().to_string());
            let mut words = line.split(' ').map(str::to_owned);
            (words.next().expect("a role"), words.collect())
        })
        .collect();
    assert_eq!(got, want);
}

/// No software seal is left (feature `ccsd-software-seal-retired`, ccsd ADR 0022): `melt dev` starts
/// the seal service under the run root first, and core with `--seal-service`, `--seal-service-uid` and the
/// service's `--seal-service-key`. No KEK file is under `<root>/ccsd/store`, and the teardown leaves no `<root>/ccsd`
/// and no seal service. No broker needs the database server to run.
#[test]
fn melt_dev_seals_ccsd_with_a_local_seal_service() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    SPAWNED.with(|s| s.borrow_mut().clear());
    let guard = stand(&spec, &root.0);
    let spawned: Vec<Spawned> = SPAWNED.with(|s| s.borrow().clone());
    let seal_at = spawned
        .iter()
        .position(|s| role_of(s) == "seal-service")
        .expect("a seal service start");
    let ccsd_at = spawned
        .iter()
        .position(|s| role_of(s) == "core")
        .expect("a core start");
    assert!(seal_at < ccsd_at, "the seal service starts before ccsd");
    let seal_dir = root.0.join("ccsd/seal").display().to_string();
    let seal_sock = root.0.join("ccsd/seal.sock").display().to_string();
    let service = words(&spawned[seal_at]);
    assert!(
        service
            .windows(2)
            .any(|w| w == ["--dir", seal_dir.as_str()])
            && service
                .windows(2)
                .any(|w| w == ["--socket", seal_sock.as_str()]),
        "{service:?}"
    );
    let ccsd = words(&spawned[ccsd_at]);
    assert!(
        ccsd.windows(2)
            .any(|w| w == ["--seal-service", seal_sock.as_str()]),
        "{ccsd:?}"
    );
    let me = me().to_string();
    assert!(
        ccsd.windows(2)
            .any(|w| w == ["--seal-service-uid", me.as_str()]),
        "{ccsd:?}"
    );
    let key = ccsd
        .windows(2)
        .find(|w| w[0] == "--seal-service-key")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| panic!("no --seal-service-key: {ccsd:?}"));
    assert!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "{key}"
    );
    assert!(
        !ccsd.iter().any(|w| w.contains("software")),
        "a software seal flag: {ccsd:?}"
    );
    let log = read(&guard.log);
    assert!(
        log.lines().any(|l| l == "ccsd: seal: operator-seal-local"),
        "{log}"
    );
    assert_eq!(seal_processes(&root.0).len(), 1, "one seal service runs");
    assert_eq!(
        kek_and_store_paths(&root.0.join("ccsd/store")),
        [root.0.join("ccsd/store/vault.db")],
        "a KEK file under the store"
    );
    assert!(guard.teardown().is_empty());
    assert!(!root.0.join("ccsd").exists(), "<root>/ccsd remains");
    assert!(
        seal_processes(&root.0).is_empty(),
        "the seal service still runs"
    );
}

#[test]
fn no_password_leaks() {
    let none = Found {
        admin: Vec::new(),
        first_admin: Vec::new(),
    };
    assert_eq!(scanned(false), none);
}

#[test]
fn leak_scan_defeat() {
    let found = scanned(true);
    for (found, file) in [
        (&found.admin, "/leak"),
        (&found.first_admin, "/leak-first-admin"),
    ] {
        assert!(
            found.len() == 1 && found[0].starts_with("file ") && found[0].ends_with(file),
            "{found:?}"
        );
    }
}

// ---- the brokers of melt init-host ---------------------------------------------------------------

#[test]
fn init_brokers_start_for_each_database_init_host_touches_and_stop() {
    let root = Root::new();
    let spec = spec("admin-only.yaml", &root.0, GOLDEN_PORT);
    let mut guard = stand(&spec, &root.0);
    let out = Path::new("/srv/dev-host");
    let config = guard
        .start_init_brokers(out)
        .unwrap_or_else(|e| panic!("{e}"));
    let databases = [
        "postgres",
        "superfield_analytics",
        "superfield_app",
        "superfield_audit",
    ];
    assert_eq!(config.admin.user, "postgres");
    assert_eq!(config.admin.database, "postgres");
    assert_eq!(
        config.admin.brokers.keys().collect::<Vec<_>>(),
        databases.iter().collect::<Vec<_>>()
    );
    for (database, broker) in &config.admin.brokers {
        assert_eq!(broker.endpoint, root.0.join("ccsd/init").join(database));
        assert!(UnixStream::connect(broker.path()).is_ok(), "{database}");
    }
    assert_eq!(config.out_dir, out);
    assert_eq!(
        (config.epoch, config.roles, config.previous_keys),
        (1, None, None)
    );
    assert_eq!(config.ccsd.socket, root.0.join("ccsd.sock"));
    assert_eq!(config.ccsd.owner_uid, me());
    assert_eq!(
        config.ccsd.delivery,
        Delivery::Broker {
            provider: "melt-pg".into()
        }
    );
    // ccsd, the stage's admin broker and one for each database.
    assert_eq!(ccsd_processes(&root.0).len(), 6);
    guard.stop_init_brokers().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ccsd_processes(&root.0).len(), 2, "the stage's own stay");
    for broker in config.admin.brokers.values() {
        assert!(UnixStream::connect(broker.path()).is_err());
    }
    let said = lines();
    let stopped = said
        .iter()
        .filter(|l| l.starts_with("stopped the init broker "))
        .count();
    assert_eq!(stopped, 4, "{said:?}");
    assert!(guard.teardown().is_empty());
    assert!(ccsd_processes(&root.0).is_empty());
}

// ---- teardown ------------------------------------------------------------------------------------

/// Every path under `root` that is a store's KEK directory, a KEK file or a store's vault: a `kek` directory, a file
/// whose name starts with `software.kek`, or a `vault.db`.
fn kek_and_store_paths(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if (is_dir && name == "kek") || name.starts_with("software.kek") || name == "vault.db" {
                found.push(entry.path());
            }
            if is_dir {
                dirs.push(entry.path());
            }
        }
    }
    found
}

#[test]
fn teardown_ends_every_role() {
    let root = Root::new();
    let spec = spec("full.yaml", &root.0, GOLDEN_PORT);
    let guard = stand(&spec, &root.0);
    // No software key is left (melt `docs/design/deploy.md`, "The CCSD stage of a dev run"): the run's own seal
    // service holds the KEK under `<root>/ccsd/seal`, and the teardown removes it with the store.
    assert!(
        root.0.join("ccsd/seal").is_dir(),
        "no seal service directory"
    );
    assert_eq!(
        kek_and_store_paths(&root.0.join("ccsd/store")),
        [root.0.join("ccsd/store/vault.db")]
    );
    let seals = seal_processes(&root.0);
    assert_eq!(seals.len(), 1, "{seals:?}");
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
    // By the run root alone, whatever the program.
    let under = format!("{}/", root.0.display());
    let left: Vec<String> = pids()
        .filter_map(|pid| fs::read(format!("/proc/{pid}/cmdline")).ok())
        .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
        .filter(|line| line.contains(&under))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    for (pid, line) in running.into_iter().chain(seals) {
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "{line}");
    }
    assert!(!root.0.join("ccsd").exists(), "<root>/ccsd remains");
    assert!(
        seal_processes(&root.0).is_empty(),
        "the seal service still runs"
    );
    assert_eq!(kek_and_store_paths(&root.0), Vec::<PathBuf>::new());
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
        let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(path);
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

/// The deploy design doc names the two session behaviours an operator meets on
/// upgrade (feature `deploy-guide-secret-store-names-the-socket`). Both came
/// with the merge of `ccsd-hand-bound-db-session-renewal` (a0164d3a1).
#[test]
fn deploy_doc_names_the_session_changes() {
    let read = |path: &str| {
        let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(path);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    let design = read("../../docs/design/deploy.md");
    let between = |from: &str, to: &str| -> String {
        let start = design
            .find(from)
            .unwrap_or_else(|| panic!("deploy.md has no {from:?}"));
        let rest = &design[start..];
        let end = rest[from.len()..]
            .find(to)
            .unwrap_or_else(|| panic!("deploy.md has no {to:?} after {from:?}"));
        rest[..from.len() + end].to_string()
    };
    let test = "a_kept_session_survives_a_broker_death_a_clean_restart_and_a_crash_with_a_confirmed_reconcile";
    let keep = between(
        "**Keeping a hand-bound session**",
        "**The one password file left.**",
    );
    for needle in ["reconcile", "UnknownSession", test] {
        assert!(
            keep.contains(needle),
            "\"Keeping a hand-bound session\" lacks {needle:?}"
        );
    }
    let process_test = read("../../../ccsd/crates/core/tests/session_keep_process.rs");
    assert!(
        process_test.contains(&format!("fn {test}()")),
        "session_keep_process.rs has no function {test}"
    );
    let rotation = between(
        "A spec that declares a ccsd-managed database credential adds a `pg_rotation:` list.",
        "\n## Stopping a deployment",
    );
    for needle in [
        "owner_uid",
        "melt deploy plan",
        "An `owner_uid` other than the deploying UID is served since 9 December 2026",
        "broker_uid",
        "OperatorSessionRenew",
    ] {
        assert!(
            rotation.contains(needle),
            "the pg_rotation text lacks {needle:?}"
        );
    }
}
