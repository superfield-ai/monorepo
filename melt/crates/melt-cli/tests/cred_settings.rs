//! `melt cred` fills in the project's CCSD settings and the command of each child role (feature
//! `melt-cred-fills-project-settings`).
//!
//! REAL: the `melt` program, `ccsd` built with cargo, and a real core on the operator seal with its Postgres broker,
//! all started as `melt cred`, on a new store in a temporary directory. Nothing is a double. One host and one UID, so
//! a settings file of another user is not covered. No Postgres runs: no test connects through the broker.
//!
//! The expected lists are written out here, not built with the filler's own table.
//!
//! Defeat runs, by hand, each in `src/cred/`: fill `--socket` whatever the user gave (`fill.rs`), and
//! `an_argument_the_user_gave_is_never_rewritten` fails. Skip `check_file` (`settings.rs`), and
//! `a_bad_file_is_refused_before_ccsd_runs` fails on the group-writable file. Fill all four child roles on every
//! `core` start, and `a_child_role_is_filled_only_when_configured` fails. Fill none, and
//! `core_starts_a_child_role_as_the_melt_program` fails.

mod support_ccsd;
// Shared with the deploy tests: not every item is used here.
#[allow(dead_code)]
mod support_ccsd_proc;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use support_ccsd::{me, Dir};
use support_ccsd_proc::{ccsd_bin, text, Proc, SealService};

static MELT: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| &*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());

/// Every key, each with a value of its own.
const FULL: &str = "\
socket: /run/p/core.sock
store: /var/p/store
store_id: \"000102030405060708090a0b0c0d0e0f\"
profile: development
users:
  core: 11
  service: 12
  allow: [21, 22]
  admin: [21, 23]
  pg_brokers:
    - {uid: 31, provider: melt-pg}
    - {uid: 32, provider: other}
seal:
  socket: /run/p/seal.sock
  uid: 41
  key: \"abababababababababababababababababababababababababababababababab\"
  dir: /var/p/seal
";

/// What [`FULL`] fills for `core`, two words to a line.
const FULL_CORE: &str = "\
--socket /run/p/core.sock
--store /var/p/store
--store-id 000102030405060708090a0b0c0d0e0f
--profile development
--service-uid 12
--allow-uid 21
--allow-uid 22
--admin 21
--admin 23
--pg-broker 31=melt-pg
--pg-broker 32=other
--seal-service /run/p/seal.sock
--seal-service-uid 41
--seal-service-key abababababababababababababababababababababababababababababababab
";

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(String::from).collect()
}

fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A directory of one test: the working directory of each command, with a settings file `f.yaml` that is not at the
/// default place.
struct Site(Dir);

impl Site {
    fn new(settings: &str) -> Site {
        let site = Site(Dir::new("cred-set"));
        site.write("f.yaml", settings);
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0 .0.join(name)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
        chmod(&self.path(name), 0o600);
    }

    fn cred(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(*MELT);
        cmd.arg("cred")
            .args(args)
            .current_dir(&self.0 .0)
            .env_clear()
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cred(args).output().unwrap()
    }

    /// The list `melt cred OPTIONS --show ARGS` prints.
    fn show(&self, options: &[&str], args: &[&str]) -> Vec<String> {
        let o = self.run(&[options, &["--show"], args].concat());
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{err}");
        assert!(err.is_empty(), "{err}");
        assert!(out.is_empty() || out.ends_with('\n'), "{out:?}");
        out.lines().map(String::from).collect()
    }
}

const F: [&str; 2] = ["--settings", "f.yaml"];

/// The child command of one role, as the filler must write it.
fn child(prefix: &str, role: &str) -> Vec<String> {
    let melt = std::fs::canonicalize(*MELT).unwrap();
    let arg = format!("{prefix}-arg");
    [
        &format!("{prefix}-bin"),
        melt.to_str().unwrap(),
        &arg,
        "cred",
        &arg,
        "--no-settings",
        &arg,
        role,
    ]
    .map(String::from)
    .to_vec()
}

#[test]
fn show_lists_every_filled_flag_for_core() {
    let site = Site::new(FULL);
    let want = [
        words(FULL_CORE),
        child("--pg-broker", "pg-broker"),
        words("--pg-workload W"),
    ]
    .concat();
    assert_eq!(site.show(&F, &["core", "--pg-workload", "W"]), want);

    // The same file at its default place needs no option, and `--no-settings` leaves it unread.
    std::fs::create_dir(site.path("deploy")).unwrap();
    site.write("deploy/cred.yaml", FULL);
    assert_eq!(site.show(&[], &["core", "--pg-workload", "W"]), want);
    assert_eq!(
        site.show(&["--no-settings"], &["core", "--frame", "x y"]),
        ["--frame", "x y"]
    );
}

#[test]
fn an_argument_the_user_gave_is_never_rewritten() {
    let site = Site::new(FULL);
    let user = ["--socket", "/other/core.sock", "--admin", "7"];
    let list = site.show(&F, &[&["core"][..], &user].concat());
    let filled: String = FULL_CORE
        .lines()
        .filter(|l| !l.starts_with("--socket ") && !l.starts_with("--admin "))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(
        list,
        [words(&filled), user.map(String::from).to_vec()].concat()
    );
    for (flag, value) in [("--socket", "/other/core.sock"), ("--admin", "7")] {
        let at: Vec<usize> = (0..list.len()).filter(|i| list[*i] == flag).collect();
        assert_eq!(at.len(), 1, "{flag}: {list:?}");
        assert_eq!(list[at[0] + 1], value);
    }

    // Byte for byte: an argument that is not UTF-8 is shown as it came.
    use std::os::unix::ffi::OsStrExt;
    let mut cmd = site.cred(&["--settings", "f.yaml", "--show", "ctl"]);
    cmd.arg(std::ffi::OsStr::from_bytes(b"a\xff b"));
    let o = cmd.output().unwrap();
    assert_eq!(o.stdout, b"--socket\n/run/p/core.sock\na\xff b\n");
}

#[test]
fn ctl_gets_the_socket_first_or_not_at_all() {
    let site = Site::new(FULL);
    assert_eq!(
        site.show(&F, &["ctl", "policy", "apply", "P"]),
        words("--socket /run/p/core.sock policy apply P")
    );
    assert_eq!(
        site.show(&F, &["ctl", "--socket", "X", "policy", "apply", "P"]),
        words("--socket X policy apply P")
    );
}

#[test]
fn create_store_and_migration_are_respected() {
    let site = Site::new(FULL);
    for (user, left_out) in [
        ("--create-store", "--store-id "),
        ("--migrate-from-software-kek D", "--seal-service "),
    ] {
        let filled: String = FULL_CORE
            .lines()
            .filter(|l| !l.starts_with(left_out))
            .map(|l| format!("{l}\n"))
            .collect();
        let args: Vec<&str> = ["core"].into_iter().chain(user.split(' ')).collect();
        assert_eq!(site.show(&F, &args), words(&format!("{filled}{user}")));
    }
}

#[test]
fn each_role_gets_only_its_own_flags() {
    let site = Site::new(FULL);
    let core_socket = "--core-socket /run/p/core.sock";
    for (role, filled) in [
        ("core", FULL_CORE),
        ("ctl", "--socket /run/p/core.sock"),
        ("approver", ""),
        (
            "seal-service",
            "--dir /var/p/seal --socket /run/p/seal.sock --allow-uid 11",
        ),
        ("pg-broker", core_socket),
        ("provider-broker", core_socket),
        ("proxy", core_socket),
        ("monitor", core_socket),
        ("mcp", core_socket),
        ("audit-shipper", core_socket),
        ("audit-sink", ""),
        ("audit-verifier", ""),
        ("checkpoint-store", ""),
    ] {
        assert_eq!(
            site.show(&F, &[role, "a", "b"]),
            words(&format!("{filled} a b")),
            "{role}"
        );
    }
}

#[test]
fn a_missing_setting_leaves_ccsds_own_answer() {
    let without: String = FULL
        .lines()
        .filter(|l| !l.starts_with("socket:"))
        .map(|l| format!("{l}\n"))
        .collect();
    let site = Site::new(&without);
    let list = site.show(&F, &["core"]);
    assert_eq!(list[0], "--store");
    let through = site.run(&[&F[..], &["core"]].concat());
    let own = Command::new(ccsd_bin("ccsd"))
        .args(&list)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let (_, err) = text(&own);
    assert!(err.contains("--socket is required"), "{err}");
    assert_eq!(text(&through).1, err);
    assert_eq!(through.status.code(), own.status.code());
    assert!(!own.status.success());

    assert_eq!(
        site.show(&[], &["ctl", "policy", "check", "P"]),
        ["policy", "check", "P"]
    );
}

#[test]
fn a_bad_file_is_refused_before_ccsd_runs() {
    let site = Site::new("socket: /a\n");
    site.write("parse.yaml", "socket: [\n");
    site.write("key.yaml", "sockets: /a\n");
    site.write("store.yaml", "store: var/store\n");
    site.write("profile.yaml", "profile: strict\n");
    site.write("mode.yaml", "socket: /a\n");
    chmod(&site.path("mode.yaml"), 0o620);
    std::os::unix::fs::symlink("f.yaml", site.path("link.yaml")).unwrap();
    for (file, says) in [
        ("missing.yaml", "no such file"),
        ("parse.yaml", ""),
        ("key.yaml", "sockets"),
        ("store.yaml", "store"),
        ("profile.yaml", "profile"),
        ("mode.yaml", "0620"),
        ("link.yaml", "not a regular file"),
        (".", "not a regular file"),
    ] {
        for show in [&[][..], &["--show"]] {
            let o = site.run(&[&["--settings", file], show, &["core"]].concat());
            let (out, err) = text(&o);
            assert_eq!(o.status.code(), Some(2), "{file}: {out}{err}");
            assert!(out.is_empty(), "{file}: {out}");
            let first = err.lines().next().unwrap_or_default();
            assert!(
                first.starts_with(&format!("melt cred: {file}: ")) && first.contains(says),
                "{file}: {err}"
            );
            assert!(!err.lines().any(|l| l.starts_with("ccsd")), "{file}: {err}");
        }
    }

    // A bad file at the default place is refused too.
    std::fs::create_dir(site.path("deploy")).unwrap();
    site.write("deploy/cred.yaml", "sockets: /a\n");
    let o = site.run(&["ctl", "policy", "check", "P"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o)
        .1
        .starts_with("melt cred: deploy/cred.yaml: unknown field sockets"));

    for (options, says) in [
        (&["--settings"][..], "needs a FILE"),
        (&["--settings", "f.yaml", "--settings", "f.yaml"], "twice"),
        (&["--settings", "f.yaml", "--no-settings", "ctl"], "exclude"),
    ] {
        let o = site.run(options);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{options:?}: {out}{err}");
        assert!(
            err.starts_with("melt cred: --settings") && err.contains(says),
            "{options:?}: {err}"
        );
    }
}

/// A site whose `f.yaml` is the whole configuration of a core on this host, sealed by a service that also starts from
/// it. The store is new. `store_id` is set, and is no store's.
fn real_site() -> Site {
    let site = Site::new("{}");
    for d in ["seal", "store", "endpoint"] {
        std::fs::create_dir(site.path(d)).unwrap();
        chmod(&site.path(d), 0o700);
    }
    // The service makes its key on its first start, and the file pins it.
    let mut first = SealService::start_as(
        site.cred(&["--no-settings", "seal-service"]),
        &site.path("seal"),
    );
    first.proc.stop();
    let at = |name: &str| site.path(name).display().to_string();
    let me = me();
    site.write(
        "f.yaml",
        &format!(
            "socket: {}\nstore: {}\nstore_id: \"{}\"\nprofile: development\n\
             users: {{core: {me}, allow: [{me}], admin: [{me}], pg_brokers: [{{uid: {me}, provider: melt-pg}}]}}\n\
             seal: {{socket: {}, uid: {me}, key: \"{}\", dir: {}}}\n",
            at("core.sock"),
            at("store/s"),
            "00".repeat(16),
            first.socket.display(),
            first.key,
            first.dir.display(),
        ),
    );
    site
}

/// A seal service and a core, both from `f.yaml`. `extra` follows `core --create-store`.
struct Core<'a> {
    site: &'a Site,
    core: Proc,
    _seal: Proc,
}

impl Core<'_> {
    fn start<'a>(site: &'a Site, extra: &[&str]) -> Core<'a> {
        let seal = Proc::spawn(
            site.cred(&[&F[..], &["seal-service"]].concat()),
            "listening on",
        );
        let core = Proc::spawn(
            site.cred(&[&F[..], &["core", "--create-store"], extra].concat()),
            "ccsd: listening on",
        );
        Core {
            site,
            core,
            _seal: seal,
        }
    }

    /// `melt cred --settings F ctl ARGS`, which must succeed. Returns its standard output.
    fn ctl(&self, args: &[&str], stdin: &[u8]) -> String {
        use std::io::Write;
        let mut child = self
            .site
            .cred(&[&F[..], &["ctl"], args].concat())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads nothing may have ended.
        let _ = child.stdin.take().unwrap().write_all(stdin);
        let o = child.wait_with_output().unwrap();
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "ctl {args:?}: {out}{err}");
        out
    }

    /// Applies a policy that lets this UID use `/app/db` through a broker.
    fn apply_policy(&self) {
        let log = self.core.log();
        let store_id = log
            .lines()
            .find(|l| l.contains("created store"))
            .and_then(|l| l.rsplit(' ').next())
            .unwrap_or_else(|| panic!("no created store line: {log}"));
        self.site.write(
            "policy.json",
            &format!(
                r#"{{"store_id":"{store_id}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["/app/db"],"tiers":[1],"max_local_lifetime_secs":3600,"scopes":["connect"],"destinations":["{UPSTREAM}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
                me()
            ),
        );
        self.ctl(&["policy", "apply", "policy.json"], b"");
    }
}

/// Never connected to: nothing listens on the discard port.
const UPSTREAM: &str = "127.0.0.1:9";

#[test]
fn core_starts_from_the_settings_alone() {
    let site = real_site();
    let core = Core::start(&site, &[]);
    // `ctl` is given no socket, so this reaches core by the setting.
    core.apply_policy();
}

#[test]
fn core_starts_a_child_role_as_the_melt_program() {
    let site = real_site();
    let user = words("--pg-workload W --proxy-workload X --monitor M --audit-shipper A");
    let args: Vec<&str> = ["core"]
        .into_iter()
        .chain(user.iter().map(String::as_str))
        .collect();
    let want = [
        child("--pg-broker", "pg-broker"),
        child("--proxy", "proxy"),
        child("--monitor", "monitor"),
        child("--audit-shipper", "audit-shipper"),
        user.clone(),
    ]
    .concat();
    // There is no file at the default place, so no option is needed.
    assert_eq!(site.show(&[], &args), want);
    for own in [["--pg-broker-bin", "/x"], ["--pg-broker-arg", "x"]] {
        let user = [&["core", "--pg-workload", "W"], &own[..]].concat();
        assert_eq!(site.show(&[], &user), user[1..], "{own:?}");
    }

    let me = me();
    site.write(
        "workload.json",
        &format!(
            r#"{{"workload":"app","workload_uid":{me},"broker_uid":{me},"broker_gid":{me},"socket_dir":"{}","socket_number":6551,"upstream":"{UPSTREAM}","path":"/app/db","database":"appdb","role":"app","scopes":["connect"]}}"#,
            site.path("endpoint").display()
        ),
    );
    let mut core = Core::start(&site, &["--pg-workload", "workload.json"]);
    core.apply_policy();
    let uid = me.to_string();
    core.ctl(
        &[
            "vault",
            "import",
            "--path",
            "/app/db",
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            "melt-pg",
        ],
        b"SYNTH-unused\n",
    );
    let digest = format!("sha256:{}", "07".repeat(32));
    core.ctl(
        &[
            "session",
            "bind",
            "--workload",
            "app",
            "--uid",
            &uid,
            "--path",
            "/app/db",
            "--destination",
            UPSTREAM,
            "--digest",
            &digest,
            "--scope",
            "connect",
            "--lifetime-secs",
            "60",
        ],
        b"",
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !core.core.log().contains("ccsd-pg-broker: listening on") {
        assert!(Instant::now() < deadline, "no broker: {}", core.core.log());
        std::thread::sleep(Duration::from_millis(25));
    }
    let brokers = children(core.core.child.id());
    let [broker] = &brokers[..] else {
        panic!("one broker: {brokers:?}");
    };
    let melt = std::fs::canonicalize(*MELT).unwrap();
    assert_eq!(
        broker[..5],
        [
            melt.to_str().unwrap(),
            "cred",
            "--no-settings",
            "pg-broker",
            "--core-socket"
        ]
    );
    core.core.stop();
}

/// The command line of each child of `parent`.
fn children(parent: u32) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{parent}/task")).unwrap() {
        let pids = std::fs::read_to_string(task.unwrap().path().join("children")).unwrap();
        for pid in pids.split_whitespace() {
            let line = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap();
            found.push(
                line.trim_end_matches('\0')
                    .split('\0')
                    .map(String::from)
                    .collect(),
            );
        }
    }
    found
}

#[test]
fn a_child_role_is_filled_only_when_configured() {
    let site = real_site();
    assert_eq!(
        site.show(
            &["--no-settings"],
            &["core", "--create-store", "--store", "D"]
        ),
        ["--create-store", "--store", "D"]
    );
    let list = site.show(&F, &["core", "--pg-workload", "W"]);
    let holds = |flag: &str| list.iter().any(|a| a == flag);
    assert!(holds("--pg-broker-bin"), "{list:?}");
    for bin in ["--proxy-bin", "--monitor-bin", "--audit-shipper-bin"] {
        assert!(!holds(bin), "{bin}: {list:?}");
    }

    // `ccsd` refuses a program for a role that is not configured, so a start with no trigger must hold none.
    let core = Core::start(&site, &[]);
    let log = core.core.log();
    for refusal in ["needs a --proxy-workload", "needs a --monitor"] {
        assert!(!log.contains(refusal), "{log}");
    }
}
