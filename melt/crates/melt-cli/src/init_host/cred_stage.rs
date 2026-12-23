//! The CCSD roles `melt init-host` starts and keeps running, from the `start` list of the project's settings file.
//!
//! `--cred-only` makes the missing directories and starts one detached keeper, `melt init-host cred-keep FILE`. The
//! keeper starts each role in order as `melt cred --settings FILE ROLE ARGS`, waits for the text that says the role is
//! ready, and starts a role that ends again. `--cred-status` and `--cred-stop` read the records both leave under
//! `state`. A role runs as the calling user, or as the user the settings give it ([`super::cred_user`]).
//!
//! The keeper and the roles get an empty environment, `/dev/null` as standard input and no argument that is not from
//! the settings. A role outlives its keeper: a new keeper takes over each one that runs, which it knows by its command
//! line and never by a recorded pid alone.
//!
//! CCSD never implies a new store. The first start of core passes `--create-store` and records the id core prints.
//! Each later one passes that id, so a store that is gone is core's refusal and never a new store.
//!
//! Canonical doc: "The CCSD roles `melt init-host` starts" and "The CCSD roles under their own users" in
//! `melt/docs/design/deploy.md`.

use std::fmt::Display;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::cred_user::{uid_of, Account, Facts};
use super::Failure;
use crate::cred::settings::{self, Settings, Start};
use crate::dev_ccsd::{
    daemon, is_hex, make_dir, printed_seal_key, printed_store_id, read, tail, write_private,
    BROKER_GRACE, CCSD_GRACE, CCSD_READY, KILL_GRACE, POLL, SEAL_READY, START_WAIT,
};
use crate::dev_run::own_binary;

/// How each value of a scaffolded settings file starts that the operator must replace (`docs/design/new.md`).
const PLACEHOLDER: &str = "FILL-IN-";
pub(super) const CORE: &str = "core";
pub(super) const SEAL: &str = "seal-service";
/// The keeper's word. It is Melt's own and not in the usage line.
const KEEP: &str = "cred-keep";
/// How each role that needs no `ready` in the settings starts the line that says it is ready.
const READY: &[(&str, &str)] = &[
    (CORE, CCSD_READY),
    (SEAL, SEAL_READY),
    ("audit-sink", "ready"),
    ("audit-verifier", "ready"),
    ("checkpoint-store", "ready"),
];
/// The pause before a role that ended starts again. It doubles with each start, and a role that ran for the longest
/// pause begins again at the shortest.
const PAUSE_MIN: Duration = Duration::from_secs(1);
const PAUSE_MAX: Duration = Duration::from_secs(30);

/// The records under `state`.
const STORE_ID: &str = "store-id";
const SEAL_KEY: &str = "seal-key";
const KEEPER_PID: &str = "keeper.pid";
const KEEPER_LOG: &str = "keeper.log";
const LOCK: &str = "lock";

/// What the keeper records of a role, beside its pid.
const STARTING: &str = "starting";
const RUNNING: &str = "running";
const ENDED: &str = "ended";
const FAILED: &str = "failed";

/// Runs the words of this stage. `None` when `args` are those of the database part.
pub fn cli(args: &[String]) -> Option<ExitCode> {
    let done = match args {
        [word, file] if word == KEEP => keep(Path::new(file)),
        _ if args.iter().any(|a| act(a).is_some()) => run(args),
        _ => return None,
    };
    Some(done.unwrap_or_else(|f| {
        eprintln!("error: {}", f.message);
        ExitCode::from(f.code)
    }))
}

type Act = fn(&Stage) -> Result<ExitCode, Failure>;

fn act(word: &str) -> Option<Act> {
    match word {
        "--cred-only" => Some(|stage| stage.start().map(|()| ExitCode::SUCCESS)),
        "--cred-status" => Some(Stage::status),
        "--cred-stop" => Some(Stage::stop),
        _ => None,
    }
}

fn run(args: &[String]) -> Result<ExitCode, Failure> {
    let (mut chosen, mut file) = (None::<Act>, None::<PathBuf>);
    let mut it = args.iter();
    while let Some(word) = it.next() {
        if let Some(act) = act(word) {
            if chosen.replace(act).is_some() {
                return Err("give one of --cred-only, --cred-status and --cred-stop, once".into());
            }
        } else if word == "--settings" {
            let value = it.next().ok_or("--settings needs a FILE")?;
            if file.replace(value.into()).is_some() {
                return Err("--settings is given twice".into());
            }
        } else {
            return Err(format!("{word} is refused: --cred-only, --cred-status and --cred-stop take only --settings FILE").into());
        }
    }
    let chosen = chosen.ok_or("no word of the CCSD roles is given")?;
    let file = file.unwrap_or_else(|| settings::DEFAULT_FILE.into());
    chosen(&Stage::read(&file)?)
}

/// The settings of the database part and their file. Only the file at the default place may be absent.
pub fn settings(named: Option<PathBuf>) -> Result<(PathBuf, Settings), String> {
    match named {
        Some(file) => Ok((file.clone(), read_named(&file)?)),
        None => {
            let file = PathBuf::from(settings::DEFAULT_FILE);
            let found = settings::read(&file)?.unwrap_or_default();
            Ok((file, found))
        }
    }
}

fn read_named(file: &Path) -> Result<Settings, String> {
    settings::read(file)?.ok_or_else(|| format!("{}: there is no such file", file.display()))
}

/// One line on standard output. A reader that left does not stop the work.
fn say(line: impl Display) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// The roles of one settings file, and where their records are.
pub struct Stage {
    settings: Settings,
    /// The settings file, absolute. It is part of every role's command line.
    file: PathBuf,
    state: PathBuf,
}

/// What the keeper last recorded of a role.
#[derive(Debug, Default, PartialEq, Eq)]
struct Record {
    state: String,
    keeper: i32,
    /// Where the role's present run starts in its log.
    from: u64,
    detail: String,
}

impl Stage {
    fn read(file: &Path) -> Result<Stage, String> {
        Stage::new(read_named(file)?, file)
    }

    /// The stage of `settings`, read from `file`. A key every word needs is refused by name when it is absent.
    pub fn new(settings: Settings, file: &Path) -> Result<Stage, String> {
        let name = file.display();
        if settings.start.is_empty() {
            return Err(format!(
                "{name}: start is required: it lists the CCSD roles this host runs"
            ));
        }
        let state = settings.state.clone().ok_or_else(|| {
            format!(
                "{name}: state is required: it is the directory of the records of the CCSD roles"
            )
        })?;
        // Not the file itself: a link there is refused by each role that reads it.
        let absolute = std::path::absolute(file)
            .ok()
            .and_then(|f| Some(fs::canonicalize(f.parent()?).ok()?.join(f.file_name()?)))
            .filter(|f| f.to_str().is_some())
            .ok_or_else(|| format!("{name}: it has no absolute path in UTF-8"))?;
        Ok(Stage {
            settings,
            file: absolute,
            state: state.into(),
        })
    }

    fn lists(&self, role: &str) -> bool {
        self.settings.start.iter().any(|e| e.role == role)
    }

    fn at(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }

    fn pid_file(&self, role: &str) -> PathBuf {
        self.at(&format!("{role}.pid"))
    }

    fn status_file(&self, role: &str) -> PathBuf {
        self.at(&format!("{role}.status"))
    }

    fn log(&self, role: &str) -> PathBuf {
        self.at(&format!("{role}.log"))
    }

    // ---- the words ---------------------------------------------------------------------------------

    /// Starts every role that does not run and waits for each. Refuses before anything is made or started.
    pub fn start(&self) -> Result<(), Failure> {
        self.check()?;
        let facts = Facts::here();
        let accounts = self.accounts(&facts)?;
        let failed = |message: String| Failure { code: 1, message };
        self.make_dirs(&facts, &accounts).map_err(failed)?;
        let _lock = self.lock().map_err(failed)?;
        let roles = &self.settings.start;
        let before: Vec<Option<i32>> = roles.iter().map(|e| self.role_pid(&e.role)).collect();
        // A keeper gives up a role CCSD refused, and it read the settings once. So a list it does not keep whole gets
        // a new keeper, which takes over the roles that run.
        let kept = |keeper| {
            roles
                .iter()
                .all(|e| self.running(&e.role, keeper).is_some())
        };
        let keeper = match self.keeper_pid() {
            Some(keeper) if kept(keeper) => keeper,
            _ => self.start_keeper().map_err(failed)?,
        };
        for (entry, before) in roles.iter().zip(before) {
            let pid = self.wait(&entry.role, keeper).map_err(failed)?;
            let how = if before == Some(pid) {
                "already running"
            } else {
                "started"
            };
            say(format_args!("{} {how} (pid {pid})", entry.role));
        }
        Ok(())
    }

    /// One line per role. Success only when each runs and a keeper would start it again.
    fn status(&self) -> Result<ExitCode, Failure> {
        let keeper = self.keeper_pid();
        let mut good = keeper.is_some();
        for role in self.settings.start.iter().map(|e| &e.role) {
            let record = self.record(role);
            let running = self.role_pid(role).and_then(|p| Some((p, uid_of(p)?)));
            let line = match (running, record.state.as_str()) {
                (Some((pid, uid)), STARTING) => {
                    format!("running (pid {pid}, UID {uid}), not ready yet")
                }
                (Some((pid, uid)), _) => format!("running (pid {pid}, UID {uid})"),
                (None, FAILED) => format!(
                    "failed: {} (log {})",
                    record.detail,
                    self.log(role).display()
                ),
                (None, _) if record.detail.is_empty() => "stopped".into(),
                (None, _) => format!("stopped: {}", record.detail),
            };
            good &= running.is_some() && record.state != STARTING;
            say(format_args!("{role} {line}"));
        }
        if keeper.is_none() {
            eprintln!("the keeper does not run, so no role is started again: run melt init-host --cred-only");
        }
        Ok(if good {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }

    /// Ends the keeper, then each role in reverse order. The store and its id, the logs and the seal key stay.
    fn stop(&self) -> Result<ExitCode, Failure> {
        let failed = |message: String| Failure { code: 1, message };
        let _lock = match self.state.exists() {
            true => Some(self.lock().map_err(failed)?),
            false => None,
        };
        let facts = Facts::here();
        let refused: Vec<String> = self
            .settings
            .start
            .iter()
            .filter_map(|e| {
                let pid = self.role_pid(&e.role)?;
                facts.may_stop(&e.role, pid, uid_of(pid)?).err()
            })
            .collect();
        if !refused.is_empty() {
            return Err(format!("nothing is stopped: {}", refused.join("\n")).into());
        }
        self.stop_keeper().map_err(failed)?;
        let mut good = true;
        for role in self.settings.start.iter().rev().map(|e| &e.role) {
            let grace = if role == CORE {
                CCSD_GRACE
            } else {
                BROKER_GRACE
            };
            let line = match self.role_pid(role) {
                None => "was not running".into(),
                Some(pid) => match end(pid, grace, || self.role_pid(role) == Some(pid)) {
                    Some(libc::SIGTERM) => format!("stopped (pid {pid})"),
                    Some(_) => format!(
                        "killed (pid {pid}): it did not end in {} s",
                        grace.as_secs()
                    ),
                    None => {
                        good = false;
                        say(format_args!("{role} is still alive (pid {pid})"));
                        continue;
                    }
                },
            };
            let _ = fs::remove_file(self.pid_file(role));
            let _ = fs::remove_file(self.status_file(role));
            say(format_args!("{role} {line}"));
        }
        Ok(if good {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }

    // ---- setting up --------------------------------------------------------------------------------

    /// The refusals of a start.
    fn check(&self) -> Result<(), String> {
        let name = self.file.display();
        if let Some(what) = placeholder(&self.settings) {
            return Err(format!("{name}: {what}: replace the {PLACEHOLDER} value"));
        }
        let Some(core) = self.settings.start.iter().find(|e| e.role == CORE) else {
            return Ok(());
        };
        if self.settings.socket.is_none() {
            return Err(format!("{name}: socket is required to start {CORE}"));
        }
        if core.args.iter().any(|a| a == "--create-store") {
            return Err(format!(
                "{name}: start: --create-store is refused in the args of {CORE}: Melt gives it on the first start alone"
            ));
        }
        let file = self.at(STORE_ID);
        if !file.exists() {
            return Ok(());
        }
        let recorded = self
            .recorded(STORE_ID, 32)
            .ok_or_else(|| format!("{}: it holds no store id of 32 hex digits", file.display()))?;
        match &self.settings.store_id {
            Some(id) if !id.eq_ignore_ascii_case(&recorded) => Err(format!(
                "{name}: store_id is {id}, and the store Melt created has the id {recorded} ({})",
                file.display()
            )),
            _ => Ok(()),
        }
    }

    /// The account of each listed role, in their order: `None` for one that asks for none and runs as the caller.
    /// Refuses, by role, every one that cannot run as the user it asks for.
    fn accounts(&self, facts: &Facts) -> Result<Vec<Option<Account>>, String> {
        let name = self.file.display();
        let refuse = |all: Vec<String>| format!("{name}: {}", all.join("\n"));
        let (mut accounts, mut refused) = (Vec::new(), Vec::new());
        for entry in &self.settings.start {
            match facts.account(&self.settings, entry) {
                Ok(account) => accounts.push(account),
                Err(e) => refused.push(e),
            }
        }
        if !refused.is_empty() {
            return Err(refuse(refused));
        }
        for (entry, account) in self.settings.start.iter().zip(&accounts) {
            let role = &entry.role;
            let wanted = account.unwrap_or(facts.me);
            if facts.is_other(*account) {
                refused.extend(facts.settings_file(role, &self.file, wanted).err());
                let seal_dir = self.settings.seal_dir.as_deref().map(Path::new);
                let own = seal_dir.filter(|_| role == SEAL).map(|d| ("seal.dir", d));
                for (key, dir) in self.dirs(role).into_iter().chain(own) {
                    refused.extend(facts.directory(role, key, dir, wanted).err());
                }
            }
            // A role that runs is left alone, and it must not be left under a user the settings no longer give.
            let running = self.role_pid(role).and_then(|p| Some((p, uid_of(p)?)));
            if let Some((pid, uid)) = running.filter(|(_, uid)| *uid != wanted.uid) {
                refused.push(format!(
                    "{role} runs as UID {uid} (pid {pid}), and the settings give it UID {}: run melt init-host --cred-stop first",
                    wanted.uid
                ));
            }
        }
        if refused.is_empty() {
            Ok(accounts)
        } else {
            Err(refuse(refused))
        }
    }

    /// Each directory `role` needs and CCSD does not make itself, and what it is.
    fn dirs(&self, role: &str) -> Vec<(&'static str, &Path)> {
        let s = &self.settings;
        let paths = match role {
            CORE => vec![
                ("the directory of socket", &s.socket),
                ("the directory above store", &s.store),
            ],
            SEAL => vec![("the directory of seal.socket", &s.seal_socket)],
            _ => Vec::new(),
        };
        paths
            .into_iter()
            .filter_map(|(key, path)| Some((key, Path::new(path.as_deref()?).parent()?)))
            .collect()
    }

    /// Makes `state` and the directories of each role that runs as the caller.
    fn make_dirs(&self, facts: &Facts, accounts: &[Option<Account>]) -> Result<(), String> {
        make_dir(&self.state)?;
        for (entry, account) in self.settings.start.iter().zip(accounts) {
            if !facts.is_other(*account) {
                for (_, dir) in self.dirs(&entry.role) {
                    make_dir(dir)?;
                }
            }
        }
        Ok(())
    }

    /// Two commands never start or stop the same roles at once.
    fn lock(&self) -> Result<fs::File, String> {
        let path = self.at(LOCK);
        let fail = |e: std::io::Error| format!("cannot lock {}: {e}", path.display());
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(fail)?;
        loop {
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(file);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(fail(e));
            }
        }
    }

    // ---- the records -------------------------------------------------------------------------------

    /// The pid in `file`, when that process has `words` after its program. A recorded pid may be any process after a
    /// restart of the host, and a zombie has no command line.
    fn pid_of(&self, file: &Path, words: &[&str]) -> Option<i32> {
        let pid: i32 = fs::read_to_string(file).ok()?.trim().parse().ok()?;
        if pid <= 1 {
            return None;
        }
        let line = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut args = line.split(|b| *b == 0).skip(1);
        words
            .iter()
            .all(|w| args.next() == Some(w.as_bytes()))
            .then_some(pid)
    }

    fn file_text(&self) -> &str {
        // `Stage::new` takes no other path.
        self.file.to_str().unwrap_or_default()
    }

    fn role_pid(&self, role: &str) -> Option<i32> {
        self.pid_of(
            &self.pid_file(role),
            &["cred", "--settings", self.file_text(), role],
        )
    }

    fn keeper_pid(&self) -> Option<i32> {
        self.pid_of(&self.at(KEEPER_PID), &["init-host", KEEP, self.file_text()])
    }

    fn record(&self, role: &str) -> Record {
        let mut record = Record::default();
        for line in read(&self.status_file(role)).lines() {
            match line.split_once('=') {
                Some(("state", v)) => record.state = v.into(),
                Some(("keeper", v)) => record.keeper = v.parse().unwrap_or_default(),
                Some(("from", v)) => record.from = v.parse().unwrap_or_default(),
                Some(("detail", v)) => record.detail = v.into(),
                _ => {}
            }
        }
        record
    }

    /// The pid of `role` when `keeper` keeps it and it is ready.
    fn running(&self, role: &str, keeper: i32) -> Option<i32> {
        let record = self.record(role);
        (record.keeper == keeper && record.state == RUNNING)
            .then(|| self.role_pid(role))
            .flatten()
    }

    /// The hex digits recorded in `name`.
    fn recorded(&self, name: &str, digits: usize) -> Option<String> {
        let text = fs::read_to_string(self.at(name)).ok()?;
        let text = text.trim();
        is_hex(text, digits).then(|| text.to_string())
    }

    /// Records `value` in `name`, on the disk before this returns. A power loss must not take the only record of the
    /// store's id.
    fn keep_record(&self, name: &str, value: &str) -> Result<(), String> {
        write_private(&self.at(name), &format!("{value}\n"))?;
        for path in [&self.at(name), &self.state] {
            fs::File::open(path)
                .and_then(|f| f.sync_all())
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Ok(())
    }

    // ---- the keeper, from outside --------------------------------------------------------------------

    /// Starts a keeper in place of any that runs, and returns its pid once it has recorded it.
    fn start_keeper(&self) -> Result<i32, String> {
        self.stop_keeper()?;
        let mut melt = Command::new(own_binary()?);
        melt.args(["init-host", KEEP]).arg(&self.file);
        let log = self.at(KEEPER_LOG);
        let mut child = daemon(melt, &[], &log, None)?;
        let pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + START_WAIT;
        while self.keeper_pid() != Some(pid) {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("the keeper ended ({status}): {}", tail(&log)));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the keeper did not start: {}", tail(&log)));
            }
            std::thread::sleep(POLL);
        }
        Ok(pid)
    }

    fn stop_keeper(&self) -> Result<(), String> {
        if let Some(pid) = self.keeper_pid() {
            end(pid, BROKER_GRACE, || self.keeper_pid() == Some(pid))
                .ok_or_else(|| format!("the keeper (pid {pid}) is still alive"))?;
        }
        let _ = fs::remove_file(self.at(KEEPER_PID));
        Ok(())
    }

    /// Waits until `keeper` says `role` runs, and returns the role's pid.
    fn wait(&self, role: &str, keeper: i32) -> Result<i32, String> {
        let deadline = Instant::now() + START_WAIT;
        let log = self.log(role);
        loop {
            // Read before the records, which a keeper that then ends may still have written.
            let alive = self.keeper_pid() == Some(keeper);
            if let Some(pid) = self.running(role, keeper) {
                return Ok(pid);
            }
            let record = self.record(role);
            if record.keeper == keeper && record.state == FAILED {
                return Err(format!(
                    "{role} refused to start: {}. Its log is {}",
                    record.detail,
                    log.display()
                ));
            }
            if !alive {
                return Err(format!(
                    "the keeper ended before {role} was ready: {}",
                    tail(&self.at(KEEPER_LOG))
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{role} is not ready after {} s, and the keeper goes on trying: {}. Its log is {}",
                    START_WAIT.as_secs(),
                    record.detail,
                    log.display()
                ));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The first value that still holds a placeholder, by its key, or by its role and argument. A UID and a key of hex
/// digits cannot hold one, because the reader refuses it.
fn placeholder(s: &Settings) -> Option<String> {
    let held = |v: &str| v.contains(PLACEHOLDER);
    let keys = [
        ("socket", &s.socket),
        ("store", &s.store),
        ("state", &s.state),
        ("seal: socket", &s.seal_socket),
        ("seal: dir", &s.seal_dir),
    ];
    if let Some((key, _)) = keys.iter().find(|k| k.1.as_deref().is_some_and(held)) {
        return Some((*key).into());
    }
    if s.users_pg_brokers.iter().any(|b| held(&b.1)) {
        return Some("users: pg_brokers: provider".into());
    }
    s.start.iter().find_map(|entry| {
        let role = &entry.role;
        if entry.ready.as_deref().is_some_and(held) {
            return Some(format!("start: ready of {role}"));
        }
        let at = entry.args.iter().position(|a| held(a))?;
        // A value is named by its flag.
        let flag = at.checked_sub(1).map(|i| &entry.args[i]);
        let named = flag.filter(|f| f.starts_with("--"));
        let argument = named.unwrap_or(&entry.args[at]);
        Some(format!("start: args of {role}: {argument}"))
    })
}

/// Sends `SIGTERM` to `pid`, and `SIGKILL` when it still runs after `grace`. Returns the signal that ended it.
fn end(pid: i32, grace: Duration, runs: impl Fn() -> bool) -> Option<libc::c_int> {
    for (signal, wait) in [(libc::SIGTERM, grace), (libc::SIGKILL, KILL_GRACE)] {
        // SAFETY: kill on a pid whose command line the caller has just read.
        unsafe { libc::kill(pid, signal) };
        let deadline = Instant::now() + wait;
        while runs() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if !runs() {
            return Some(signal);
        }
    }
    None
}

// ---- the keeper ----------------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// The keeper: starts the roles and starts each again when it ends, until `SIGTERM`. It ends no role.
fn keep(file: &Path) -> Result<ExitCode, Failure> {
    let handler: extern "C" fn(libc::c_int) = on_term;
    // SAFETY: the handler only stores to an atomic. A role gets the default action back when it is executed.
    unsafe { libc::signal(libc::SIGTERM, handler as libc::sighandler_t) };
    let stage = Stage::read(file)?;
    // Read again: the file may have changed since the command that started this keeper checked it.
    let facts = Facts::here();
    let accounts = stage.accounts(&facts)?;
    let me = std::process::id();
    write_private(&stage.at(KEEPER_PID), &format!("{me}\n"))?;
    let mut roles: Vec<Kept> = stage
        .settings
        .start
        .iter()
        .zip(accounts)
        .map(|(entry, account)| Kept::new(&stage, entry, account, facts.is_other(account)))
        .collect();
    while !STOP.load(Ordering::SeqCst) {
        // A role starts only while each one before it is ready: core needs its seal service.
        let mut before_ready = true;
        for role in &mut roles {
            role.tick(before_ready);
            before_ready &= role.ready;
        }
        std::thread::sleep(POLL);
    }
    Ok(ExitCode::SUCCESS)
}

/// One role under the keeper.
struct Kept<'a> {
    stage: &'a Stage,
    entry: &'a Start,
    /// The user the settings give the role. `None` runs it as the keeper's.
    account: Option<Account>,
    /// That user is not the keeper's.
    other: bool,
    pid: Option<i32>,
    /// `None` for a role an earlier keeper started.
    child: Option<Child>,
    from: u64,
    /// The present run printed its ready text.
    said_ready: bool,
    /// The next role may start.
    ready: bool,
    started: Instant,
    pause: Duration,
    due: Instant,
    /// CCSD refused the start, so it is not tried again.
    refused: bool,
}

impl<'a> Kept<'a> {
    fn new(stage: &'a Stage, entry: &'a Start, account: Option<Account>, other: bool) -> Kept<'a> {
        let mut kept = Kept {
            stage,
            entry,
            account,
            other,
            pid: stage.role_pid(&entry.role),
            child: None,
            from: stage.record(&entry.role).from,
            said_ready: false,
            ready: false,
            started: Instant::now(),
            pause: PAUSE_MIN,
            due: Instant::now(),
            refused: false,
        };
        if kept.pid.is_some() {
            kept.runs();
        } else {
            kept.record(ENDED, "");
        }
        kept
    }

    /// Whether the role says that it is ready. One that does not is never waited for.
    fn has_ready_text(&self) -> bool {
        self.entry.ready.is_some() || READY.iter().any(|r| r.0 == self.entry.role)
    }

    fn says_ready(&self, text: &str) -> bool {
        match &self.entry.ready {
            Some(wanted) => text.contains(wanted.as_str()),
            None => READY
                .iter()
                .filter(|r| r.0 == self.entry.role)
                .any(|r| text.lines().any(|l| l.starts_with(r.1))),
        }
    }

    fn record(&self, state: &str, detail: &str) {
        let text = format!(
            "state={state}\nkeeper={}\nfrom={}\ndetail={}\n",
            std::process::id(),
            self.from,
            detail.replace('\n', " ")
        );
        if let Err(e) = write_private(&self.stage.status_file(&self.entry.role), &text) {
            eprintln!("{}: {e}", self.entry.role);
        }
    }

    /// A process of the role runs now.
    fn runs(&mut self) {
        self.said_ready = false;
        self.ready = !self.has_ready_text();
        self.started = Instant::now();
        self.record(if self.ready { RUNNING } else { STARTING }, "");
    }

    fn tick(&mut self, may_start: bool) {
        let Some(pid) = self.pid else {
            if may_start && !self.refused && Instant::now() >= self.due {
                self.launch();
            }
            return;
        };
        let ended = match &mut self.child {
            Some(child) => child.try_wait().ok().flatten().map(Some),
            // Its status went to another process.
            None => (self.stage.role_pid(&self.entry.role) != Some(pid)).then_some(None),
        };
        if !self.ready {
            self.look();
        }
        let Some(status) = ended else { return };
        (self.pid, self.child) = (None, None);
        let _ = fs::remove_file(self.stage.pid_file(&self.entry.role));
        let said = last_words(&self.output());
        if !self.said_ready && status.and_then(|s| s.code()) == Some(2) {
            self.refused = true;
            self.ready = false;
            self.record(FAILED, &said);
            return;
        }
        if self.ready && self.started.elapsed() >= PAUSE_MAX {
            self.pause = PAUSE_MIN;
        }
        let status = status.map_or("status unknown".into(), |s| s.to_string());
        self.again(&format!("it ended ({status}): {said}"));
    }

    /// The role does not run. It starts again after the pause.
    fn again(&mut self, why: &str) {
        self.ready = false;
        self.due = Instant::now() + self.pause;
        let detail = format!("{why}. It starts again in {} s", self.pause.as_secs());
        eprintln!("{}: {detail}", self.entry.role);
        self.record(ENDED, &detail);
        self.pause = (self.pause * 2).min(PAUSE_MAX);
    }

    fn launch(&mut self) {
        let role = &self.entry.role;
        let log = self.stage.log(role);
        self.from = fs::metadata(&log).map_or(0, |m| m.len());
        self.record(STARTING, "");
        let started = own_binary()
            .and_then(|melt| {
                let mut cmd = Command::new(melt);
                cmd.args(["cred", "--settings"])
                    .arg(&self.stage.file)
                    .arg(role)
                    .args(self.stage.args(self.entry)?);
                if self.other {
                    // From inside a directory a user reaches files the directories above it would keep from it.
                    cmd.current_dir("/");
                }
                if let Some(Account { uid, gid }) = self.account {
                    melt_runtime::as_account(&mut cmd, uid, gid);
                }
                daemon(cmd, &[], &log, None)
            })
            .and_then(|mut child| {
                write_private(&self.stage.pid_file(role), &format!("{}\n", child.id()))
                    .inspect_err(|_| {
                        // Nothing could find or end a role with no record. Without CAP_KILL a role of another
                        // user stays, and a wait for it would not end.
                        if child.kill().is_ok() {
                            let _ = child.wait();
                        }
                    })?;
                Ok(child)
            });
        match started {
            Ok(child) => {
                self.pid = i32::try_from(child.id()).ok();
                self.child = Some(child);
                self.runs();
            }
            Err(e) => self.again(&format!("it cannot be started: {e}")),
        }
    }

    /// The whole lines of the present run. CCSD writes a line in pieces.
    fn output(&self) -> String {
        use std::io::{Read, Seek, SeekFrom};
        let mut bytes = Vec::new();
        let _ = fs::File::open(self.stage.log(&self.entry.role)).and_then(|mut f| {
            f.seek(SeekFrom::Start(self.from))?;
            f.read_to_end(&mut bytes)
        });
        bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Reads the role's output for what Melt records and for its ready text.
    fn look(&mut self) {
        let text = self.output();
        if let Err(e) = self.stage.record_printed(&self.entry.role, &text) {
            self.record(STARTING, &e);
            return;
        }
        if self.says_ready(&text) {
            (self.said_ready, self.ready) = (true, true);
            self.record(RUNNING, "");
        }
    }
}

impl Stage {
    /// Records the seal key or the new store's id that `role` printed in `text`.
    fn record_printed(&self, role: &str, text: &str) -> Result<(), String> {
        let (name, digits, printed) = match role {
            SEAL if self.settings.seal_key.is_none() => (SEAL_KEY, 64, printed_seal_key(text)),
            CORE => (STORE_ID, 32, printed_store_id(text)),
            _ => return Ok(()),
        };
        match printed {
            Some(value) if self.recorded(name, digits).as_deref() != Some(value) => {
                self.keep_record(name, value)
            }
            _ => Ok(()),
        }
    }

    /// What follows the role on its command line: what Melt recorded and the settings lack, then the entry's own
    /// arguments, which win.
    fn args(&self, entry: &Start) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        if entry.role == CORE {
            let given = |flag: &str| entry.args.iter().any(|a| a == flag);
            if self.settings.store_id.is_none() && !given("--store-id") {
                if self.recorded(STORE_ID, 32).is_none() {
                    // An earlier keeper may have ended between the store's creation and its record.
                    self.record_printed(CORE, &read(&self.log(CORE)))?;
                }
                match self.recorded(STORE_ID, 32) {
                    Some(id) => out.extend(["--store-id".into(), id]),
                    None => out.push("--create-store".into()),
                }
            }
            if self.lists(SEAL) && self.settings.seal_key.is_none() && !given("--seal-service-key")
            {
                if let Some(key) = self.recorded(SEAL_KEY, 64) {
                    out.extend(["--seal-service-key".into(), key]);
                }
            }
        }
        out.extend(entry.args.iter().cloned());
        Ok(out)
    }
}

/// Why a program ended, from its output: the last line in its own name, such as `ccsd: `, or else its last line. A
/// usage text may follow the reason.
fn last_words(text: &str) -> String {
    let own = |l: &&str| {
        l.split_once(": ")
            .is_some_and(|(name, _)| name.starts_with("ccsd") && !name.contains(' '))
    };
    let lines = || text.lines().filter(|l| !l.trim().is_empty());
    lines()
        .rfind(own)
        .or_else(|| lines().next_back())
        .unwrap_or("it printed nothing")
        .to_string()
}
