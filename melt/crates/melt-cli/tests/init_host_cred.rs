//! `melt init-host` sets up, starts and keeps the CCSD roles of the project's settings (feature
//! `melt-init-host-starts-ccsd-roles`), each as the user they give it
//! (`melt-init-host-starts-ccsd-roles-as-their-own-users`).
//!
//! REAL: the `melt` program in every part: the command, the keeper, core and the operator seal service, on a new store in
//! a temporary directory. The full run has a real Postgres from `melt_runtime::testpg` and real brokers. Nothing is a
//! double. Each test has a directory, settings file and sockets of its own, and ends its processes when it drops.
//!
//! NOT PROVEN (evidence tier: advisory): one host and one UID. No host restart is run: a killed role and a stopped
//! keeper stand in for it. The audit roles are not started. A role under another user is refused here, or checked with
//! injected capabilities and owners (`MELT_TEST_CRED_CAPS`, `MELT_TEST_CRED_OWNERS`). None starts:
//! `init_host_cred_users_hand_run.rs` does that on a host with three accounts.
//!
//! Defeat runs, by hand, each in `src/init_host/cred_stage.rs`: pass `--create-store` on every start of core, and
//! `a_role_that_exits_is_started_again_on_the_same_store` fails. Take no running role over, and
//! `a_second_run_starts_nothing` fails. Let `dev_ccsd::daemon` inherit standard input, and
//! `the_phrase_reaches_no_started_role` fails. Start a role without `as_account`, and
//! `a_role_starts_as_the_user_of_its_entry` fails. In `src/init_host/cred_user.rs`, leave out the capability check, and
//! `another_user_without_the_capabilities_is_refused` fails. Let UID 0 through, and `root_and_unknown_users_are_refused`
//! fails.

mod support_ccsd;
// Shared with the deploy tests: not every item is used here.
#[allow(dead_code)]
mod support_ccsd_proc;

use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::USER;
use support_ccsd::{me, Dir};
use support_ccsd_proc::{text, Proc};

static MELT: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
const SEAL_ALONE: &str = "start: [{role: seal-service}]\n";
/// The host is busy, so a wait for a process is long. A test that passes never waits this long.
const LONG: Duration = Duration::from_secs(120);

/// One host: a directory with the settings file `f.yaml` and everything it names.
struct Site(Dir);

impl Drop for Site {
    fn drop(&mut self) {
        let _ = self.init(&["--cred-stop"]);
    }
}

impl Site {
    /// `f.yaml` holds every key but `start`, then `start`.
    fn new(start: &str) -> Site {
        let site = Site(Dir::new("ihc"));
        site.settings(&[], start);
        site
    }

    /// A seal service and core, which gets `args`, a YAML list.
    fn with_core(args: &str) -> Site {
        Site::new(&format!(
            "start:\n  - role: seal-service\n  - {{role: core, args: {args}}}\n"
        ))
    }

    /// Writes `f.yaml` without the top keys of `without`.
    fn settings(&self, without: &[&str], start: &str) {
        let (root, me) = (self.0 .0.display(), me());
        let text: String = [
            format!("socket: {root}/run/core.sock"),
            format!("store: {root}/var/store"),
            format!("state: {root}/state"),
            format!("users: {{core: {me}, allow: [{me}], admin: [{me}], pg_brokers: [{{uid: {me}, provider: melt-pg}}]}}"),
            format!("seal: {{socket: {root}/seal/s.sock, uid: {me}, dir: {root}/key}}"),
        ]
        .iter()
        .filter(|l| !without.iter().any(|w| l.starts_with(&format!("{w}:"))))
        .map(|l| format!("{l}\n"))
        .collect();
        self.write("f.yaml", &format!("{text}{start}"));
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
        std::fs::set_permissions(self.path(name), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0 .0.join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// The settings file as every started command line names it.
    fn file(&self) -> String {
        let dir = std::fs::canonicalize(&self.0 .0).unwrap();
        dir.join("f.yaml").display().to_string()
    }

    fn melt(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(*MELT);
        cmd.args(args)
            .current_dir(&self.0 .0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// `melt init-host ARGS --settings f.yaml`.
    fn init(&self, args: &[&str]) -> Output {
        self.melt(&[&["init-host"], args, &["--settings", "f.yaml"]].concat())
            .output()
            .unwrap()
    }

    /// [`Site::init`], which must succeed. Returns its standard output.
    fn init_ok(&self, args: &[&str]) -> String {
        let o = self.init(args);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {out}{err}");
        out
    }

    /// `melt cred --settings f.yaml ctl ARGS`, which must succeed.
    fn ctl(&self, args: &[&str], stdin: &[u8]) {
        let mut child = self
            .melt(&[&["cred", "--settings", "f.yaml", "ctl"], args].concat())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads nothing may have ended.
        let _ = child.stdin.take().unwrap().write_all(stdin);
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(0), "ctl {args:?}: {:?}", text(&o));
    }

    fn store_id(&self) -> String {
        self.read("state/store-id").trim().to_string()
    }

    /// Applies a policy that lets this UID reach a database at `destination`.
    fn apply_policy(&self, destination: &str) {
        let policy = format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["/melt/db/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["connect"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
            self.store_id(),
            me()
        );
        self.write("policy.json", &policy);
        self.ctl(&["policy", "apply", "policy.json"], b"");
    }

    /// The pid recorded in `state/NAME.pid`, when a process has it.
    fn pid(&self, name: &str) -> Option<u32> {
        let pid = self
            .read(&format!("state/{name}.pid"))
            .trim()
            .parse()
            .ok()?;
        (!cmdline(pid).is_empty()).then_some(pid)
    }

    fn live(&self, name: &str) -> u32 {
        self.pid(name).unwrap_or_else(|| {
            panic!(
                "{name} does not run: {}{}",
                self.read(&format!("state/{name}.log")),
                self.read("state/keeper.log")
            )
        })
    }

    /// Every process whose command line names this site's settings file.
    fn processes(&self) -> Vec<Vec<String>> {
        let file = self.file();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .map(cmdline)
            .filter(|line| line.contains(&file))
            .collect()
    }
}

/// The words of a process. Empty when it is gone or a zombie.
fn cmdline(pid: u32) -> Vec<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let line = String::from_utf8_lossy(&bytes);
    line.split_terminator('\0').map(String::from).collect()
}

fn wait_for<T>(what: &str, within: Duration, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(v) = found() {
            return v;
        }
        assert!(Instant::now() < deadline, "no {what} within {within:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn is_store_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn cred_only_starts_the_roles_of_the_settings() {
    let site = Site::with_core("[]");
    let out = site.init_ok(&["--cred-only"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    let melt = std::fs::canonicalize(*MELT).unwrap().display().to_string();
    for (line, role) in lines.iter().zip(["seal-service", "core"]) {
        let pid = site.live(role);
        assert_eq!(*line, format!("{role} started (pid {pid})"));
        assert_eq!(
            cmdline(pid)[..5],
            [&melt, "cred", "--settings", &site.file(), role].map(String::from)
        );
        let owner = std::fs::metadata(format!("/proc/{pid}")).unwrap().uid();
        assert_eq!(owner, me(), "{role}");
        assert_eq!(mode(&site.path(&format!("state/{role}.log"))), 0o600);
    }
    // Core pins the key of the service this run started.
    let key = site.read("state/seal-key").trim().to_string();
    let core = cmdline(site.live("core"));
    let at = core.iter().position(|a| a == "--seal-service-key").unwrap();
    assert_eq!(core[at + 1], key);

    assert!(is_store_id(&site.store_id()), "{:?}", site.store_id());
    assert_eq!(mode(&site.path("state/store-id")), 0o600);
    site.apply_policy("127.0.0.1:9");

    let status = site.init_ok(&["--cred-status"]);
    let want: String = ["seal-service", "core"]
        .map(|r| format!("{r} running (pid {}, UID {})\n", site.live(r), me()))
        .concat();
    assert_eq!(status, want);
}

#[test]
fn a_second_run_starts_nothing() {
    let site = Site::with_core("[]");
    site.init_ok(&["--cred-only"]);
    let names = ["keeper", "seal-service", "core"];
    let pids = names.map(|n| site.live(n));
    let already: String = names[1..]
        .iter()
        .zip(&pids[1..])
        .map(|(role, pid)| format!("{role} already running (pid {pid})\n"))
        .collect();
    assert_eq!(site.init_ok(&["--cred-only"]), already);
    assert_eq!(names.map(|n| site.live(n)), pids);
    assert_eq!(site.processes().len(), 3, "{:?}", site.processes());

    // With the keeper gone the roles run on, and a new keeper takes them over.
    // SAFETY: kill on the keeper of this test's site.
    unsafe { libc::kill(pids[0] as i32, libc::SIGKILL) };
    wait_for("end of the keeper", LONG, || {
        site.pid("keeper").is_none().then_some(())
    });
    let o = site.init(&["--cred-status"]);
    assert_eq!(o.status.code(), Some(1), "{:?}", text(&o));
    assert_eq!(site.init_ok(&["--cred-only"]), already);
    assert_eq!([site.live("seal-service"), site.live("core")], pids[1..]);
    assert_eq!(site.processes().len(), 3, "{:?}", site.processes());
}

#[test]
fn a_role_that_exits_is_started_again_on_the_same_store() {
    // A killed core leaves its store unclean, and CCSD opens that only with a responder to confirm it.
    let site = Site::with_core(&format!("[--responder, \"{}\"]", me()));
    site.init_ok(&["--cred-only"]);
    let first = site.live("core");
    assert!(cmdline(first).contains(&"--create-store".to_string()));
    let id = site.store_id();
    // SAFETY: kill on the core of this test's site.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    let second = wait_for("new core", Duration::from_secs(10), || {
        site.pid("core").filter(|p| *p != first)
    });
    let line = cmdline(second);
    let at = line.iter().position(|a| a == "--store-id");
    assert_eq!(
        at.map(|i| line[i + 1].clone()),
        Some(id.clone()),
        "{line:?}"
    );
    assert!(!line.contains(&"--create-store".to_string()), "{line:?}");
    // It opens the store and serves.
    wait_for("status of a ready core", LONG, || {
        site.init(&["--cred-status"]).status.success().then_some(())
    });
    assert_eq!(site.live("core"), second);
    assert_eq!(site.store_id(), id);
    let opened = format!("with store id {id}");
    let log = site.read("state/core.log");
    assert!(
        log.lines()
            .any(|l| l.starts_with("ccsd: opened store") && l.ends_with(&opened)),
        "{log}"
    );
}

#[test]
fn a_start_ccsd_refuses_is_not_tried_again() {
    let site = Site::with_core("[--no-such-flag]");
    let o = site.init(&["--cred-only"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}{err}");
    let log = std::fs::canonicalize(site.path("state/core.log")).unwrap();
    assert!(err.contains("core refused to start"), "{err}");
    assert!(err.contains(log.to_str().unwrap()), "{err}");
    // The refusal is said, and not the usage text that follows it.
    assert!(err.contains("--no-such-flag"), "{err}");
    std::thread::sleep(Duration::from_secs(5));
    let refusals = site
        .read("state/core.log")
        .lines()
        .filter(|l| l.starts_with("ccsd: ") && l.contains("--no-such-flag"))
        .count();
    assert_eq!(refusals, 1, "{}", site.read("state/core.log"));

    let o = site.init(&["--cred-status"]);
    let (out, _) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    let core = out.lines().find(|l| l.starts_with("core ")).unwrap();
    assert!(core.starts_with("core failed: "), "{out}");
    assert!(core.contains("--no-such-flag"), "{out}");
    assert!(out.starts_with("seal-service running (pid "), "{out}");

    // With the settings mended, the next run starts what is missing.
    let seal = site.live("seal-service");
    site.settings(&[], "start: [{role: seal-service}, {role: core}]\n");
    let out = site.init_ok(&["--cred-only"]);
    assert_eq!(
        out,
        format!(
            "seal-service already running (pid {seal})\ncore started (pid {})\n",
            site.live("core")
        )
    );
}

#[test]
fn cred_stop_ends_every_role_and_keeps_the_store() {
    let site = Site::with_core("[]");
    site.init_ok(&["--cred-only"]);
    let (seal, core, id) = (
        site.live("seal-service"),
        site.live("core"),
        site.store_id(),
    );
    let out = site.init_ok(&["--cred-stop"]);
    assert_eq!(
        out,
        format!("core stopped (pid {core})\nseal-service stopped (pid {seal})\n")
    );
    assert_eq!(site.processes(), Vec::<Vec<String>>::new());
    let log = site.read("state/core.log");
    assert!(
        log.lines().any(|l| l == "ccsd: store closed cleanly"),
        "{log}"
    );
    assert!(site.path("var/store/journal.log").exists());
    assert_eq!(site.store_id(), id);
    let o = site.init(&["--cred-status"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o).0, "seal-service stopped\ncore stopped\n");

    site.init_ok(&["--cred-only"]);
    let line = cmdline(site.live("core"));
    assert!(line.contains(&id), "{line:?}");
    assert!(!line.contains(&"--create-store".to_string()), "{line:?}");
    assert_eq!(site.store_id(), id);

    // A `store_id` that is not the created store's is refused by name.
    site.init_ok(&["--cred-stop"]);
    let f = site.read("f.yaml");
    site.write("f.yaml", &format!("store_id: \"{}\"\n{f}", "ab".repeat(16)));
    let o = site.init(&["--cred-only"]);
    let (_, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("store_id") && err.contains(&id), "{err}");
    assert_eq!(site.processes(), Vec::<Vec<String>>::new());
}

#[test]
fn cred_only_needs_its_settings() {
    let both = "start: [{role: seal-service}, {role: core}]\n";
    let site = Site::new("");
    for (without, start, key) in [
        (&[][..], "", "start"),
        (&["state"], both, "state"),
        (&["socket"], both, "socket"),
    ] {
        site.settings(without, start);
        let o = site.init(&["--cred-only"]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{key}: {out}{err}");
        assert!(
            err.contains(&format!(": {key} is required")),
            "{key}: {err}"
        );
        assert!(out.is_empty(), "{key}: {out}");
        assert_eq!(site.processes(), Vec::<Vec<String>>::new(), "{key}");
        let made: Vec<_> = std::fs::read_dir(&site.0 .0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(made, ["f.yaml"], "{key}");
    }
    // A host that runs the seal service alone has no core, and so no socket of one.
    site.settings(&["socket", "store"], SEAL_ALONE);
    let out = site.init_ok(&["--cred-only"]);
    assert_eq!(
        out,
        format!("seal-service started (pid {})\n", site.live("seal-service"))
    );
    assert!(!site.path("run").exists() && !site.path("var").exists());
}

#[test]
fn directories_are_made_once_and_never_changed() {
    let site = Site::new(SEAL_ALONE);
    site.init_ok(&["--cred-only"]);
    for made in ["state", "seal"] {
        assert_eq!(mode(&site.path(made)), 0o700, "{made}");
        let owner = std::fs::metadata(site.path(made)).unwrap().uid();
        assert_eq!(owner, me(), "{made}");
    }

    let site = Site::new(SEAL_ALONE);
    std::fs::create_dir(site.path("state")).unwrap();
    std::fs::set_permissions(site.path("state"), std::fs::Permissions::from_mode(0o750)).unwrap();
    site.init_ok(&["--cred-only"]);
    assert_eq!(mode(&site.path("state")), 0o750);
}

// ---- the user of a role --------------------------------------------------------------------------

/// Users of this host that are neither root nor this one.
fn others() -> impl Iterator<Item = u32> {
    (1..65_536).filter(|uid| *uid != me() && has_user(*uid))
}

fn has_user(uid: u32) -> bool {
    // SAFETY: getpwuid returns null or a pointer to libc's own record, and only the pointer is looked at.
    !unsafe { libc::getpwuid(uid) }.is_null()
}

/// The value of `name` in `/proc/PID/status`.
fn status_of(pid: u32, name: &str) -> String {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = text.lines().find_map(|l| l.strip_prefix(name)).unwrap();
    line.trim_start_matches(':').trim().to_string()
}

/// `NoNewPrivs` of `pid`, which must run with every UID this one's and no effective capability.
fn no_new_privs(pid: u32) -> String {
    let uid = me().to_string();
    let uids = status_of(pid, "Uid");
    assert!(uids.split_whitespace().all(|u| u == uid), "{uids}");
    assert_eq!(
        u64::from_str_radix(&status_of(pid, "CapEff"), 16).unwrap(),
        0
    );
    status_of(pid, "NoNewPrivs")
}

impl Site {
    /// A site whose settings hold `users`, the keys before `allow`, and `start`.
    fn with_users(users: &str, start: &str) -> Site {
        let site = Site::new("");
        site.users(users, start);
        site
    }

    fn users(&self, users: &str, start: &str) {
        self.settings(&["users"], "");
        let me = me();
        let rest = self.read("f.yaml");
        self.write(
            "f.yaml",
            &format!("{rest}users: {{{users}allow: [{me}], admin: [{me}]}}\n{start}"),
        );
    }

    /// `--cred-only` with the capabilities to start another user, and `owners` as the owner of each path.
    fn start_with_facts(&self, owners: &[(&str, u32)]) -> Output {
        let root = std::fs::canonicalize(&self.0 .0).unwrap();
        // The settings file is named by its resolved path, and the directories as the settings hold them.
        let owners: String = [&root, &self.0 .0]
            .iter()
            .flat_map(|root| {
                owners
                    .iter()
                    .map(move |(name, uid)| format!("{}={uid}\n", root.join(name).display()))
            })
            .collect();
        self.melt(&["init-host", "--cred-only", "--settings", "f.yaml"])
            .env("MELT_TEST_CRED_CAPS", "c0")
            .env("MELT_TEST_CRED_OWNERS", owners)
            .output()
            .unwrap()
    }

    /// `--cred-only` exits 2, starts nothing and makes nothing. Returns what it said.
    fn refused(&self) -> String {
        let o = self.init(&["--cred-only"]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{out}{err}");
        assert_eq!(out, "");
        assert_eq!(self.processes(), Vec::<Vec<String>>::new());
        let made: Vec<_> = std::fs::read_dir(&self.0 .0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(made, ["f.yaml"]);
        err
    }
}

/// The line of `text` that names `role` first, after the file's name if any.
fn line_of<'a>(text: &'a str, role: &str) -> &'a str {
    text.lines()
        .find(|l| l.contains(&format!("{role}: ")) || l.contains(&format!("{role} ")))
        .unwrap_or_else(|| panic!("{role}: {text}"))
}

#[test]
fn a_role_starts_as_the_user_of_its_entry() {
    let site = Site::with_users(
        "",
        &format!(
            "start: [{{role: seal-service}}, {{role: core, user: {}}}]\n",
            me()
        ),
    );
    site.init_ok(&["--cred-only"]);
    let core = site.live("core");
    assert_eq!(no_new_privs(core), "1");
    let status = site.init_ok(&["--cred-status"]);
    let want = format!("core running (pid {core}, UID {})", me());
    assert!(status.lines().any(|l| l == want), "{status}");
}

#[test]
fn users_core_and_users_service_are_the_defaults() {
    let mut others = others();
    let (core, service) = (others.next().unwrap(), others.next().unwrap());
    let users = format!("core: {core}, service: {service}, ");
    let site = Site::with_users(&users, "start: [{role: seal-service}, {role: core}]\n");
    // Neither user can be used here, so each refusal says which one the stage resolved.
    let err = site.refused();
    for (role, uid, key) in [
        ("core", core, "users.core"),
        ("seal-service", service, "users.service"),
    ] {
        let line = line_of(&err, role);
        assert!(line.contains(&format!("UID {uid}, ")), "{role}: {err}");
        assert!(line.contains(key), "{role}: {err}");
    }

    // The entry's user wins over both. The seal service serves `users.core` unless its arguments say otherwise.
    let me = me();
    site.users(
        &users,
        &format!("start:\n  - {{role: seal-service, user: {me}, args: [--allow-uid, \"{me}\"]}}\n  - {{role: core, user: {me}}}\n"),
    );
    site.init_ok(&["--cred-only"]);
    for role in ["seal-service", "core"] {
        assert_eq!(no_new_privs(site.live(role)), "1", "{role}");
    }
}

#[test]
fn another_user_without_the_capabilities_is_refused() {
    let held = u64::from_str_radix(&status_of(std::process::id(), "CapEff"), 16).unwrap();
    assert_eq!(held & 0xc0, 0, "this test needs an account without them");
    let uid = others().next().unwrap();
    let start = format!("start: [{{role: seal-service}}, {{role: core, user: {uid}}}]\n");
    let err = Site::with_users("", &start).refused();
    for part in ["core ", &format!("UID {uid},"), "CAP_SETUID", "CAP_SETGID"] {
        assert!(err.contains(part), "{part}: {err}");
    }
}

#[test]
fn root_and_unknown_users_are_refused() {
    let me = me();
    let start =
        |user: &str| format!("start: [{{role: seal-service}}, {{role: core, user: {user}}}]\n");
    // Each case is looked at, so a broken check shows every one it lets through.
    let wrong: Vec<String> = [
        ("0".to_string(), "user"),
        // A group that is not root's does not make root another user.
        ("\"0:1\"".into(), "user"),
        (format!("\"{me}:0\""), "group"),
    ]
    .into_iter()
    .filter_map(|(user, what)| {
        let err = Site::with_users("", &start(&user)).refused();
        let want = format!(
            ": core: its user in start names root's {what} (0), and no CCSD role runs with it\n"
        );
        (!err.ends_with(&want)).then(|| format!("{user}: {err}"))
    })
    .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    let unknown = (60_000..u32::MAX).find(|uid| !has_user(*uid)).unwrap();
    // The kernel takes the last UID for "no change", which would leave the role the caller's.
    for uid in [unknown, u32::MAX] {
        let err = Site::with_users("", &start(&uid.to_string())).refused();
        assert!(err.contains("core: "), "{err}");
        assert!(err.contains(&uid.to_string()), "{err}");
        assert!(
            err.contains("no such user") || err.contains("no user"),
            "{err}"
        );
    }
    let err = Site::with_users("", &start(&format!("\"{me}:{}\"", u32::MAX))).refused();
    assert!(err.contains("core: ") && err.contains("no user"), "{err}");
}

#[test]
fn a_directory_of_the_wrong_owner_is_refused() {
    let mut others = others();
    let (user, wrong) = (others.next().unwrap(), others.next().unwrap());
    let start = format!(
        "start:\n  - {{role: seal-service, user: {user}}}\n  - {{role: core, user: {user}}}\n"
    );
    let site = Site::with_users("", &start);
    for dir in ["run", "var", "seal", "key"] {
        std::fs::create_dir(site.path(dir)).unwrap();
    }
    let owners = |run| {
        [
            ("f.yaml", 0),
            ("run", run),
            ("var", user),
            ("seal", user),
            ("key", user),
        ]
    };
    let o = site.start_with_facts(&owners(wrong));
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    let run = site.path("run").display().to_string();
    for part in [
        "core ",
        &format!("the directory of socket {run} belongs to UID {wrong}"),
        &format!("UID {user},"),
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert_eq!(site.processes(), Vec::<Vec<String>>::new());
    assert!(!site.path("state").exists());

    // A missing one is refused too, and not made.
    std::fs::remove_dir(site.path("key")).unwrap();
    let (_, err) = text(&site.start_with_facts(&owners(user)));
    assert!(
        err.contains("seal-service ") && err.contains("seal.dir"),
        "{err}"
    );
    assert!(!site.path("key").exists() && !site.path("state").exists());
    std::fs::create_dir(site.path("key")).unwrap();

    // With every owner right these checks pass. The keeper then reads the true facts, and no role starts as the caller.
    let o = site.start_with_facts(&owners(user));
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}{err}");
    assert!(
        err.contains("the keeper ended") && err.contains("CAP_SETUID"),
        "{err}"
    );
    assert_eq!(site.processes(), Vec::<Vec<String>>::new());
    assert!(!site.path("state/core.log").exists());
    assert!(!site.path("state/seal-service.log").exists());
}

#[test]
fn a_role_that_runs_under_an_earlier_user_is_refused() {
    let site = Site::with_users("", SEAL_ALONE);
    site.init_ok(&["--cred-only"]);
    let (keeper, seal) = (site.live("keeper"), site.live("seal-service"));
    std::fs::create_dir(site.path("key")).ok();
    let user = others().next().unwrap();
    site.users(
        "",
        &format!("start: [{{role: seal-service, user: {user}}}]\n"),
    );
    let o = site.start_with_facts(&[("f.yaml", 0), ("seal", user), ("key", user)]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    let runs = format!("seal-service runs as UID {} (pid {seal})", me());
    assert!(err.contains(&runs) && err.contains("--cred-stop"), "{err}");
    assert_eq!(
        (site.live("keeper"), site.live("seal-service")),
        (keeper, seal)
    );
}

#[test]
fn the_one_account_model_is_unchanged() {
    let site = Site::with_users("", "start: [{role: seal-service}, {role: core}]\n");
    site.init_ok(&["--cred-only"]);
    let own = status_of(std::process::id(), "NoNewPrivs");
    for role in ["seal-service", "core"] {
        // Nothing is asked of the kernel for it, so it has what this process has.
        assert_eq!(no_new_privs(site.live(role)), own, "{role}");
    }
}

// ---- the full run --------------------------------------------------------------------------------

const SCOPE: &str = "connect";
/// The number in each broker's socket name. No TCP port is opened.
const SOCKET: u16 = 6584;
const DATABASES: [&str; 4] = [
    "postgres",
    "superfield_app",
    "superfield_analytics",
    "superfield_audit",
];
const ROLES: [(&str, &str); 3] = [
    ("app_rw", "superfield_app"),
    ("analytics_w", "superfield_analytics"),
    ("audit_w", "superfield_audit"),
];

/// A broker for `role` on `database` in `endpoint`, under `ctl session keep`, both the `melt` program.
fn keep_broker(site: &Site, upstream: &str, endpoint: &Path, role: &str, db: &str) -> Proc {
    let (uid, socket, number) = (
        me().to_string(),
        site.path("run/core.sock"),
        SOCKET.to_string(),
    );
    let (path, workload) = (format!("/melt/db/{role}"), format!("w-{role}-{db}"));
    let digest = format!("sha256:{}", "07".repeat(32));
    let mut cmd = Command::new(*MELT);
    cmd.args(["cred", "--settings"])
        .arg(site.path("f.yaml"))
        .args(["ctl", "session", "keep", "--workload", &workload])
        .args(["--uid", &uid, "--path", &path, "--destination", upstream])
        .args(["--digest", &digest, "--scope", SCOPE, "--", *MELT])
        .args(["cred", "--no-settings", "pg-broker", "--core-socket"])
        .arg(&socket)
        .args(["--broker-uid", &uid, "--socket-dir"])
        .arg(endpoint)
        .args(["--socket-number", &number, "--upstream", upstream])
        .args(["--path", &path, "--database", db, "--role", role])
        .args(["--scope", SCOPE]);
    Proc::spawn(cmd, "ccsd-pg-broker: listening on")
}

/// A passwordless login through the broker in `endpoint`: who Postgres says it is.
fn login_at(endpoint: &Path, user: &str, db: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: endpoint.display().to_string(),
        port: SOCKET,
        user: user.into(),
        password: Redacted::new(String::new()),
        database: db.into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c
        .query("select current_user", &[])
        .map_err(|e| e.to_string())?;
    Ok(rows.rows[0][0].clone().unwrap_or_default())
}

#[test]
fn the_socket_comes_from_the_settings() {
    let pg = melt_runtime::testpg::start();
    let upstream = format!("{}:{}", pg.host, pg.port);
    let site = Site::with_core("[]");
    site.init_ok(&["--cred-only"]);
    site.apply_policy(&upstream);
    let uid = me().to_string();
    let admin_path = format!("/melt/db/{USER}");
    site.ctl(
        &[
            "vault",
            "import",
            "--path",
            &admin_path,
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            "melt-pg",
        ],
        format!("{}\n", pg.password).as_bytes(),
    );
    let endpoints: Vec<Dir> = DATABASES.iter().map(|_| Dir::new("ihc-adm")).collect();
    let admin: Vec<Proc> = DATABASES
        .iter()
        .zip(&endpoints)
        .map(|(db, ep)| keep_broker(&site, &upstream, &ep.0, USER, db))
        .collect();
    let brokers: Vec<String> = DATABASES
        .iter()
        .zip(&endpoints)
        .map(|(db, ep)| format!("{db}={}:{SOCKET}", ep.0.display()))
        .collect();
    let full = |out: &str, more: &[&str]| {
        let mut args = vec!["--out", out, "--owner-uid", &uid, "--generate"];
        for b in &brokers {
            args.extend(["--admin-broker", b]);
        }
        args.extend(more);
        site.init(&args)
    };

    let core = site.live("core");
    let o = full("host", &[]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}{err}");
    assert!(
        out.contains(&format!("core already running (pid {core})\n")),
        "{out}"
    );
    for (role, _) in ROLES {
        assert!(
            out.contains(&format!("/melt/db/{role} version 1")),
            "{role}: {out}"
        );
    }

    // The core the settings name holds each password: a broker of the role logs in with it.
    for (role, db) in ROLES {
        let ep = Dir::new("ihc-role");
        let broker = keep_broker(&site, &upstream, &ep.0, role, db);
        assert_eq!(
            login_at(&ep.0, role, db),
            Ok(role.to_string()),
            "{}",
            broker.log()
        );
    }

    // A path given on the command line wins. Nothing listens there. The run sets new passwords in
    // Postgres before it stores them, so it comes after the logins.
    let other = site.path("other.sock").display().to_string();
    let o = full("host2", &["--ccsd-socket", &other]);
    let (out, err) = text(&o);
    assert_ne!(o.status.code(), Some(0), "{out}{err}");
    assert!(err.contains(&other), "{err}");
    drop(admin);

    // With neither, the refusal names both.
    site.init_ok(&["--cred-stop"]);
    site.settings(&["socket"], "");
    let o = full("host3", &[]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    assert!(
        err.contains("--ccsd-socket is required") && err.contains("the key `socket` in f.yaml"),
        "{err}"
    );
}

/// A published test vector of the word list, and no host's phrase.
const PHRASE: &str = "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title";

#[test]
fn the_phrase_reaches_no_started_role() {
    let site = Site::with_core("[]");
    let mut full = site
        .melt(&["init-host", "--settings", "f.yaml", "--out", "host"])
        .args(["--owner-uid", &me().to_string(), "--admin-broker"])
        .arg(format!("postgres={}:{SOCKET}", site.path("none").display()))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // The roles start while standard input is open and still empty.
    let names = ["keeper", "seal-service", "core"];
    let pids = wait_for("running roles", LONG, || {
        if let Some(status) = full.try_wait().unwrap() {
            panic!("init-host ended first ({status})");
        }
        let ready = site.read("state/core.log").contains("ccsd: listening on ");
        ready.then(|| names.map(|n| site.live(n)))
    });
    let check = || {
        for (name, pid) in names.iter().zip(pids) {
            let input = std::fs::read_link(format!("/proc/{pid}/fd/0")).unwrap();
            assert_eq!(input, Path::new("/dev/null"), "{name}");
            let mut held = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
            assert!(held.is_empty(), "{name} has an environment");
            held.extend(std::fs::read(format!("/proc/{pid}/cmdline")).unwrap());
            let held = String::from_utf8_lossy(&held).into_owned();
            assert!(!held.is_empty(), "{name}");
            for word in PHRASE.split(' ') {
                assert!(!held.contains(word), "{name} holds {word:?}: {held:?}");
            }
        }
    };
    check();
    let mut input = full.stdin.take().unwrap();
    writeln!(input, "{PHRASE}").unwrap();
    drop(input);
    // The run took the phrase and went on to the database part, which has no broker here.
    let o = full.wait_with_output().unwrap();
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    assert!(!err.contains("phrase"), "{err}");
    assert!(err.contains("broker"), "{err}");
    // The same processes still run, and none got the phrase or wrote it.
    assert_eq!(names.map(|n| site.live(n)), pids);
    check();
    for name in names {
        let log = site.read(&format!("state/{name}.log"));
        assert!(!log.contains("sausage"), "{name}: {log}");
    }
}
