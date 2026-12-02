//! `melt dev scan` and `melt dev private-keys`: what a dev run leaked.
//!
//! `scan` searches the files under a run's root, and the argv and environment of the caller's processes, for every
//! secret value of the run. `private-keys` searches the files under the root for private keys. Each plants a control
//! first and fails when its own check misses it. Each fails on a file, a directory or a process it cannot read. No
//! line either prints holds a value or key bytes: every line goes through [`printable`].
//!
//! Canonical doc: "Dev run checks" in `melt/docs/design/deploy.md`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, FileType};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use aho_corasick::{AhoCorasick, MatchKind};
use melt_test::password::byte_forms;
use regex::bytes::Regex;
use sha2::{Digest, Sha256};

/// The shortest line of a secrets file that is a value.
pub const MIN_VALUE_BYTES: usize = 16;

/// The test hook of a debug build: with this variable set, `scan` searches for no value at all, so it misses its
/// control and fails. It can make `scan` fail and do nothing else.
pub const EMPTY_VALUES_HOOK: &str = "MELT_DEV_SCAN_TEST_EMPTY_VALUES";

/// The other test hook of a debug build: with this variable set to process ids separated by commas, `scan` reads
/// only its own process and those. It narrows the search, so a narrowed scan says so and proves nothing about a
/// run. A value that is not such a list refuses the command. It keeps one test's processes out of another's scan.
pub const PROCESSES_HOOK: &str = "MELT_DEV_SCAN_TEST_PROCESSES";

const USAGE: &str = "usage: melt dev scan --root <dir> --secrets <dir> [--keep <path>]... | \
                     melt dev private-keys --root <dir> [--allow <file>] [--keep <path>]...";

/// How much older than the oldest secret a process must be before its unreadable environment is passed over.
const OLDER_BY: Duration = Duration::from_secs(5);

/// A private key armor with what makes it a key: it ends its line, base64 follows it, with or without blanks, or an
/// escaped newline and base64 follow it. An armor followed by other text or a NUL byte is a program constant.
static PEM_KEY: LazyLock<Regex> = LazyLock::new(|| {
    constant(
        r"(?-u)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[\t\n\x0b\x0c\r ]*$|[\t ]*[A-Za-z0-9+/]{16,}|(?:\\+r)?\\+n[A-Za-z0-9+/])",
    )
});

/// The armor alone, which [`printable`] never writes anything after.
static ARMOR: LazyLock<Regex> =
    LazyLock::new(|| constant(r"(?-u)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"));

/// A P-256 PKCS#8 private key in DER up to its key bytes: version 0, the id-ecPublicKey and prime256v1 algorithm
/// identifier, and the key's two octet strings.
static DER_KEY: LazyLock<Regex> = LazyLock::new(|| {
    constant(
        r"(?s-u)\x02\x01\x00\x30\x13\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07\x04(?:\x81.|[\x00-\x7f])\x30(?:\x81.|[\x00-\x7f])\x02\x01\x01\x04\x20",
    )
});

/// The tag of the public key that follows the 32 key bytes of a DER key.
const DER_PUBLIC_TAG: &[u8] = &[0xa1, 0x44];

/// The bytes after the prefix that say whether it is a key: 32 key bytes and the public key tag after them.
const DER_AFTER: usize = 34;

/// The bytes kept from one read to the next, for a DER key that runs across them: more than the 35 bytes the prefix
/// matches in and the [`DER_AFTER`] that follow it.
const DER_TAIL: usize = 128;

fn constant(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a constant pattern")
}

// ---- the values ---------------------------------------------------------------------------------

/// The values of one secrets file named `name`: each of its lines of at least [`MIN_VALUE_BYTES`] bytes but PEM
/// armor. In a `*.pem` file the lines of a certificate block, from its `BEGIN ... CERTIFICATE` armor to its `END`
/// armor, are public and are left out too. A block with no `END` is not left out.
pub fn values_in<'a>(name: &OsStr, content: &'a [u8]) -> Vec<&'a [u8]> {
    let pem = name.as_bytes().ends_with(b".pem");
    let mut values = Vec::new();
    // The lines of a certificate block that has not ended.
    let mut block: Option<Vec<&[u8]>> = None;
    for line in content.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.starts_with(b"-----") {
            let armor = line.trim_ascii_end();
            let certificate = pem && armor.ends_with(b"CERTIFICATE-----");
            if certificate && armor.starts_with(b"-----END ") {
                block = None;
            } else {
                values.extend(block.take().into_iter().flatten());
                if certificate && armor.starts_with(b"-----BEGIN ") {
                    block = Some(Vec::new());
                }
            }
        } else if line.len() >= MIN_VALUE_BYTES {
            block.as_mut().unwrap_or(&mut values).push(line);
        }
    }
    values.extend(block.into_iter().flatten());
    values
}

/// The search for every form of every value: plaintext and the encoded forms of [`byte_forms`], in any ASCII case.
struct Matcher(Option<AhoCorasick>);

impl Matcher {
    fn new(values: &BTreeSet<Vec<u8>>) -> Result<Matcher, String> {
        let forms: BTreeSet<Vec<u8>> = values
            .iter()
            .flat_map(|value| byte_forms(value))
            .map(|(_, form)| form)
            .filter(|form| !form.is_empty())
            .collect();
        if forms.is_empty() {
            return Ok(Matcher(None));
        }
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::Standard)
            .build(&forms)
            .map(|search| Matcher(Some(search)))
            .map_err(|e| format!("cannot search for the values: {e}"))
    }

    fn holds(&self, bytes: &[u8]) -> bool {
        self.0.as_ref().is_some_and(|search| search.is_match(bytes))
    }

    fn holds_stream(&self, reader: impl Read) -> io::Result<bool> {
        let Some(search) = &self.0 else {
            return Ok(false);
        };
        let mut matches = search
            .try_stream_find_iter(reader)
            .map_err(io::Error::other)?;
        Ok(matches.next().transpose()?.is_some())
    }
}

// ---- private keys -------------------------------------------------------------------------------

/// Whether `bytes` hold a DER private key. A program that holds the prefix with no key bytes holds the public key tag
/// at once after it. A key whose own first bytes are that tag still has it again after its 32 bytes, so it is a key.
/// A match whose [`DER_AFTER`] bytes are not read yet waits, unless these are the last bytes.
fn der_key(bytes: &[u8], at_end: bool) -> bool {
    let mut from = 0;
    while let Some(found) = DER_KEY.find_at(bytes, from) {
        let after = &bytes[found.end()..];
        let constant = after.starts_with(DER_PUBLIC_TAG)
            && after.get(DER_AFTER - 2..DER_AFTER) != Some(DER_PUBLIC_TAG);
        if (at_end || after.len() >= DER_AFTER) && !constant {
            return true;
        }
        from = found.start() + 1;
    }
    false
}

/// Whether `reader` holds a private key, and the SHA-256 of all it holds.
fn read_for_key(mut reader: impl BufRead) -> io::Result<(bool, [u8; 32])> {
    let mut digest = Sha256::new();
    let (mut line, mut tail, mut found) = (Vec::new(), Vec::new(), false);
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        digest.update(&line);
        if !found {
            found = PEM_KEY.is_match(line.strip_suffix(b"\n").unwrap_or(&line));
        }
        if !found {
            tail.extend_from_slice(&line);
            found = der_key(&tail, false);
            tail.drain(..tail.len().saturating_sub(DER_TAIL));
        }
    }
    Ok((found || der_key(&tail, true), digest.finalize().into()))
}

/// Whether `reader` holds a private key: a PEM key armor, or a P-256 PKCS#8 DER key.
pub fn holds_private_key(reader: impl BufRead) -> io::Result<bool> {
    read_for_key(reader).map(|(found, _)| found)
}

/// The SHA-256 digests an allow file lists, one in hex on each line. Any other line allows nothing.
fn allowed_digests(text: &[u8]) -> BTreeSet<[u8; 32]> {
    text.split(|b| *b == b'\n')
        .filter_map(|line| {
            let hex = std::str::from_utf8(line.trim_ascii()).ok()?;
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let mut digest = [0u8; 32];
            for (byte, at) in digest.iter_mut().zip((0..64).step_by(2)) {
                *byte = u8::from_str_radix(&hex[at..at + 2], 16).ok()?;
            }
            Some(digest)
        })
        .collect()
}

// ---- the report ---------------------------------------------------------------------------------

/// What one check found.
#[derive(Debug)]
pub struct Report {
    /// The lines to print. None holds a secret value or key bytes.
    pub lines: Vec<String>,
    /// True only when everything was checked, every control was found, and nothing leaked.
    pub passed: bool,
}

/// The findings of one check, as bytes, before [`printable`] makes them lines.
struct Findings {
    command: &'static str,
    lines: Vec<Vec<u8>>,
    hits: usize,
    unchecked: usize,
    /// Processes whose environment was not read and does not fail the check.
    passed_over: usize,
    failures: usize,
}

impl Findings {
    fn new(command: &'static str) -> Findings {
        Findings {
            command,
            lines: Vec::new(),
            hits: 0,
            unchecked: 0,
            passed_over: 0,
            failures: 0,
        }
    }

    /// One line: `before`, then the path, then `after`.
    fn line(&mut self, before: &str, path: &Path, after: &str) {
        let mut line = format!("{}: {before}", self.command).into_bytes();
        line.extend_from_slice(path.as_os_str().as_bytes());
        line.extend_from_slice(after.as_bytes());
        self.lines.push(line);
    }

    fn text(&mut self, text: &str) {
        self.line(text, Path::new(""), "");
    }

    /// A secret that is where it must not be.
    fn hit(&mut self, before: &str, path: &Path, after: &str) {
        self.hits += 1;
        self.line(before, path, after);
    }

    /// Something that could not be checked, which fails the check.
    fn unchecked(&mut self, before: &str, path: &Path, error: &io::Error) {
        self.unchecked += 1;
        self.line(before, path, &format!(" cannot be checked: {error}"));
    }

    /// A control or a step of the check that failed.
    fn failure(&mut self, before: &str, path: &Path, after: &str) {
        self.failures += 1;
        self.line(before, path, after);
    }

    fn report(self, values: &Matcher) -> Report {
        Report {
            passed: self.hits == 0 && self.unchecked == 0 && self.failures == 0,
            lines: self.lines.iter().map(|l| printable(l, values)).collect(),
        }
    }
}

/// `line` as it may be printed: what a value form covers is blanked, so is everything from a private key armor on, and
/// no control character is written.
fn printable(line: &[u8], values: &Matcher) -> String {
    let mut hidden = vec![false; line.len()];
    if let Some(search) = &values.0 {
        for found in search.find_overlapping_iter(line) {
            hidden[found.start()..found.end()].fill(true);
        }
    }
    if let Some(armor) = ARMOR.find(line) {
        hidden[armor.start()..].fill(true);
    }
    let mut shown = Vec::with_capacity(line.len());
    for (at, byte) in line.iter().enumerate() {
        if !hidden[at] {
            shown.push(*byte);
        } else if at == 0 || !hidden[at - 1] {
            shown.extend_from_slice(b"[redacted]");
        }
    }
    String::from_utf8_lossy(&shown)
        .chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

// ---- the walk -----------------------------------------------------------------------------------

/// True for a directory a dev run keeps delivered secret files in, which `scan` and `private-keys` leave out:
/// melt's `native/<deployment>.files`, beside the record `native/<deployment>.json`, and fastenv's
/// `<state>/secret-files`, in a state directory that holds its journal, `journal/journal.log`.
pub fn default_kept(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return false;
    };
    let is_file = |path: PathBuf| fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if name == "secret-files" {
        return is_file(parent.join("journal").join("journal.log"));
    }
    let Some(deployment) = name.as_bytes().strip_suffix(b".files") else {
        return false;
    };
    if deployment.is_empty() || parent.file_name() != Some(OsStr::new("native")) {
        return false;
    }
    let record = [deployment, b".json"].concat();
    is_file(parent.join(OsStr::from_bytes(&record)))
}

/// What a walk comes upon.
enum Seen<'a> {
    Entry(&'a Path, FileType),
    /// A default kept directory, left out.
    Kept(&'a Path),
    Unreadable(&'a Path, io::Error),
}

/// Walk `root`, following no link, leaving out each path of `kept` and each default kept directory. A file or
/// directory that went away while the walk ran holds nothing.
fn walk(root: &Path, kept: &[PathBuf], see: &mut dyn FnMut(Seen<'_>)) {
    let left_out = |path: &Path| kept.iter().any(|k| path.starts_with(k));
    if left_out(root) {
        return;
    }
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let listed = fs::read_dir(&dir).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
        let mut entries = match listed {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir != root => continue,
            Err(e) => {
                see(Seen::Unreadable(&dir, e));
                continue;
            }
        };
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if left_out(&path) {
                continue;
            }
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    see(Seen::Unreadable(&path, e));
                    continue;
                }
            };
            if kind.is_dir() && default_kept(&path) {
                see(Seen::Kept(&path));
                continue;
            }
            see(Seen::Entry(&path, kind));
            if kind.is_dir() {
                dirs.push(path);
            }
        }
    }
}

/// Open a file the walk listed, following no link and waiting on no pipe. `None` when it is gone, or no longer a
/// file.
fn open_listed(path: &Path) -> io::Result<Option<File>> {
    let opened = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path);
    match opened {
        Ok(file) => Ok(file.metadata()?.is_file().then_some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The key check of one file: its digest when it holds a private key.
fn key_in(path: &Path) -> io::Result<Option<[u8; 32]>> {
    let Some(file) = open_listed(path)? else {
        return Ok(None);
    };
    let (found, digest) = read_for_key(BufReader::new(file))?;
    Ok(found.then_some(digest))
}

// ---- the controls -------------------------------------------------------------------------------

/// A private directory under the root that holds the planted controls of one check. Dropping it removes it.
struct Control(PathBuf);

impl Control {
    fn new(root: &Path) -> io::Result<Control> {
        let dir = root.join(format!(".melt-dev-control-{}", random_hex()?));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Control(dir))
    }

    fn plant(&self, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.0.join(name);
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .write_all(bytes)?;
        Ok(path)
    }

    /// A fresh P-256 private key, planted as PEM and as DER.
    fn plant_keys(&self) -> io::Result<[(PathBuf, &'static str); 2]> {
        let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
        Ok([
            (
                self.plant("planted.pem", key.serialize_pem().as_bytes())?,
                "PEM key",
            ),
            (self.plant("planted.der", &key.serialize_der())?, "DER key"),
        ])
    }

    fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(&self.0)
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Run a check on its controls, through the walk the real check takes, and name each control it does not find.
fn find_controls(
    root: &Path,
    kept: &[PathBuf],
    controls: &[(PathBuf, &str)],
    check: &str,
    holds: impl Fn(&Path) -> bool,
    findings: &mut Findings,
) {
    let mut found = BTreeSet::new();
    walk(root, kept, &mut |seen| {
        if let Seen::Entry(path, kind) = seen {
            if kind.is_file() && controls.iter().any(|(c, _)| c == path) && holds(path) {
                found.insert(path.to_path_buf());
            }
        }
    });
    for (path, what) in controls {
        if !found.contains(path) {
            let before = format!("missed control: the {check} did not find the planted {what} in ");
            findings.failure(&before, path, "");
        }
    }
}

// ---- the processes ------------------------------------------------------------------------------

/// The process table `scan` reads.
#[derive(Debug, Clone)]
pub struct Processes {
    /// `/proc`.
    pub proc_dir: PathBuf,
    /// The user whose processes are read.
    pub uid: u32,
    /// This process, which must be among those read.
    pub own: u32,
    /// `None`: every process of the user. `Some`: this process and these alone ([`PROCESSES_HOOK`]).
    pub only: Option<BTreeSet<u32>>,
}

impl Processes {
    pub fn of_this_user() -> Processes {
        Processes {
            proc_dir: PathBuf::from("/proc"),
            // SAFETY: geteuid cannot fail.
            uid: unsafe { libc::geteuid() },
            own: std::process::id(),
            only: None,
        }
    }

    /// Whether the check reads the process `pid`.
    fn takes(&self, pid: u32) -> bool {
        pid == self.own || self.only.as_ref().is_none_or(|only| only.contains(&pid))
    }
}

/// The process ids of a [`PROCESSES_HOOK`] value. `None` when it is not a list of them.
fn process_ids(list: &OsStr) -> Option<BTreeSet<u32>> {
    list.to_str()?
        .split(',')
        .map(|pid| pid.parse().ok())
        .collect()
}

/// The state, the thread count and the start time, in clock ticks since boot, that `<proc>/<pid>/stat` gives.
fn stat_of(process: &Path) -> io::Result<(u8, u64, u64)> {
    let stat = fs::read(process.join("stat"))?;
    let after_name = stat.iter().rposition(|b| *b == b')').map_or(0, |at| at + 1);
    let fields: Vec<&str> = std::str::from_utf8(&stat[after_name..])
        .map_err(io::Error::other)?
        .split_ascii_whitespace()
        .collect();
    let number = |at: usize| fields.get(at).and_then(|f| f.parse::<u64>().ok());
    match (
        fields.first().and_then(|f| f.bytes().next()),
        number(17),
        number(19),
    ) {
        (Some(state), Some(threads), Some(start)) => Ok((state, threads, start)),
        _ => Err(io::Error::other("the process status does not read")),
    }
}

fn no_such_process(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// True when the process whose file did not read has ended, and so holds nothing.
pub(crate) fn ended(process: &Path, error: &io::Error) -> bool {
    no_such_process(error)
        || match stat_of(process) {
            Ok((state, threads, _)) => matches!(state, b'Z' | b'X') && threads <= 1,
            Err(e) => no_such_process(&e),
        }
}

/// True when the process was made before every secret existed. False whenever a time cannot be read. Its environment
/// is set when its program starts, so it holds no secret unless it ran another program since: Linux gives the time
/// the process was made, never the time of its last program start, and that is the limit of passing it over.
fn started_before(processes: &Processes, process: &Path, secrets_made: Option<SystemTime>) -> bool {
    let started = || {
        let (_, _, ticks) = stat_of(process).ok()?;
        let uptime = fs::read_to_string(processes.proc_dir.join("uptime")).ok()?;
        let uptime: f64 = uptime.split_ascii_whitespace().next()?.parse().ok()?;
        // SAFETY: sysconf takes any name.
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let age = Duration::try_from_secs_f64(uptime - ticks as f64 / per_second as f64).ok()?;
        SystemTime::now().checked_sub(age)
    };
    match (started(), secrets_made) {
        (Some(started), Some(made)) => made
            .duration_since(started)
            .is_ok_and(|older| older >= OLDER_BY),
        _ => false,
    }
}

/// Search the argv and the environment of each of the user's processes. One that cannot be read fails the check,
/// unless it ended, or it keeps its environment unreadable and started before the secrets did.
fn check_processes(
    processes: &Processes,
    values: &Matcher,
    secrets_made: Option<SystemTime>,
    findings: &mut Findings,
) {
    let listed = fs::read_dir(&processes.proc_dir)
        .and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
    let entries = match listed {
        Ok(entries) => entries,
        Err(e) => {
            findings.unchecked("the processes in ", &processes.proc_dir, &e);
            return;
        }
    };
    let mut pids: Vec<(u32, PathBuf)> = entries
        .iter()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
        .filter(|(pid, _)| processes.takes(*pid))
        .collect();
    pids.sort();
    let mut own_read = false;
    for (pid, dir) in pids {
        match fs::metadata(&dir) {
            Ok(owner) if owner.uid() != processes.uid => continue,
            Ok(_) => {}
            Err(e) if no_such_process(&e) => continue,
            Err(e) => {
                findings.unchecked("the process ", Path::new(&pid.to_string()), &e);
                continue;
            }
        }
        let mut parts_read = 0;
        for part in ["cmdline", "environ"] {
            match fs::read(dir.join(part)) {
                Ok(bytes) => {
                    parts_read += 1;
                    if values.holds(&bytes) {
                        findings.hits += 1;
                        findings.text(&format!("a secret value is in the {part} of process {pid}"));
                    }
                }
                Err(e) if ended(&dir, &e) => {}
                Err(_) if part == "environ" && started_before(processes, &dir, secrets_made) => {
                    findings.passed_over += 1;
                    findings.text(&format!(
                        "not checked: the environ of process {pid} is unreadable, and the process started before \
                         the secrets"
                    ));
                }
                Err(e) => {
                    let what = format!("the {part} of process {pid}");
                    findings.unchecked(&what, Path::new(""), &e);
                }
            }
        }
        own_read |= pid == processes.own && parts_read == 2;
    }
    if !own_read {
        let missing = io::Error::other("this process is not read among them");
        findings.unchecked("the processes in ", &processes.proc_dir, &missing);
    }
}

// ---- scan ---------------------------------------------------------------------------------------

/// What `melt dev scan` searches.
#[derive(Debug, Clone)]
pub struct Scan {
    pub root: PathBuf,
    pub secrets: PathBuf,
    /// Paths left out besides the secrets directory and the default kept directories.
    pub keep: Vec<PathBuf>,
    /// The test hook ([`EMPTY_VALUES_HOOK`]): search for no value.
    pub empty_values: bool,
}

/// The values of every file under `secrets`, and when the oldest of the directory and its files was made, when the
/// file system says. Links are followed: a value is a value wherever its file is.
fn read_values(secrets: &Path, findings: &mut Findings) -> (BTreeSet<Vec<u8>>, Option<SystemTime>) {
    let mut values = BTreeSet::new();
    let mut made: Vec<Option<SystemTime>> = Vec::new();
    let mut listed = BTreeSet::new();
    let mut paths = vec![secrets.to_path_buf()];
    while let Some(path) = paths.pop() {
        let read = fs::metadata(&path).and_then(|meta| {
            if meta.is_dir() {
                if listed.insert((meta.dev(), meta.ino())) {
                    made.push(meta.created().ok());
                    for entry in fs::read_dir(&path)? {
                        paths.push(entry?.path());
                    }
                }
            } else if meta.is_file() {
                made.push(meta.created().ok());
                let content = fs::read(&path)?;
                let name = path.file_name().unwrap_or_default();
                values.extend(values_in(name, &content).into_iter().map(<[u8]>::to_vec));
            }
            Ok(())
        });
        if let Err(e) = read {
            findings.unchecked("the secrets path ", &path, &e);
        }
    }
    let oldest = made
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().min());
    (values, oldest)
}

/// The directory an argument names, as its real path.
fn directory(flag: &str, path: &Path) -> Result<PathBuf, String> {
    let real = fs::canonicalize(path).map_err(|e| format!("{flag}: {e}"))?;
    if !real.is_dir() {
        return Err(format!("{flag}: not a directory"));
    }
    Ok(real)
}

/// The real paths of `keep`. One that does not resolve leaves nothing out.
fn kept_paths(keep: &[PathBuf]) -> Vec<PathBuf> {
    keep.iter()
        .filter_map(|path| fs::canonicalize(path).ok())
        .collect()
}

/// `melt dev scan`. `Err` is a refusal: nothing was searched.
pub fn scan(scan: &Scan, processes: &Processes) -> Result<Report, String> {
    let root = directory("--root", &scan.root)?;
    let secrets = directory("--secrets", &scan.secrets)?;
    let mut kept = kept_paths(&scan.keep);
    kept.push(secrets.clone());
    let mut findings = Findings::new("melt dev scan");
    if processes.only.is_some() {
        findings.text(&format!(
            "NARROWED by the test hook {PROCESSES_HOOK}: only this process and the ones it names are searched, so \
             this scan proves nothing about a run"
        ));
    }
    let (mut values, secrets_made) = read_values(&secrets, &mut findings);
    let secret_values = values.len();
    if secret_values == 0 {
        let after = format!(" holds no value of at least {MIN_VALUE_BYTES} bytes to search for");
        findings.failure("", &secrets, &after);
    }

    // The control: a fresh value and a PEM and a DER key, planted under the root, that this check must find.
    let planted = Control::new(&root).and_then(|control| {
        let value = format!("melt-dev-control-{}", random_hex()?);
        let value_file = control.plant("planted.value", value.as_bytes())?;
        let keys = control.plant_keys()?;
        Ok((control, value, value_file, keys))
    });
    let (control, value, value_file, keys) = match planted {
        Ok(planted) => planted,
        Err(e) => {
            let after = format!(": {e}");
            findings.failure("cannot plant the positive control under ", &root, &after);
            return Ok(findings.report(&Matcher::new(&values)?));
        }
    };
    let name = OsStr::new("planted.value");
    values.extend(
        values_in(name, value.as_bytes())
            .into_iter()
            .map(<[u8]>::to_vec),
    );
    // What no printed line may hold, whatever the hook does to the search.
    let redaction = Matcher::new(&values)?;
    if scan.empty_values {
        values.clear();
    }
    let search = Matcher::new(&values)?;
    let failed_before = findings.failures;
    find_controls(
        &root,
        &kept,
        &[(value_file, "control value")],
        "value check",
        |path| {
            open_listed(path)
                .and_then(|file| file.map_or(Ok(false), |file| search.holds_stream(file)))
                .unwrap_or(false)
        },
        &mut findings,
    );
    find_controls(
        &root,
        &kept,
        &keys,
        "private key check",
        |path| matches!(key_in(path), Ok(Some(_))),
        &mut findings,
    );
    if let Err(e) = control.remove() {
        let after = format!(": {e}");
        findings.failure("cannot remove the control directory under ", &root, &after);
    }
    // A check that missed a control proves nothing, so it searches no further.
    if findings.failures > failed_before {
        return Ok(findings.report(&redaction));
    }

    walk(&root, &kept, &mut |seen| match seen {
        Seen::Kept(dir) => findings.line("kept, not searched: ", dir, ""),
        Seen::Unreadable(path, e) => findings.unchecked("", path, &e),
        Seen::Entry(path, kind) => {
            if path.file_name().is_some_and(|n| search.holds(n.as_bytes())) {
                findings.hit("a secret value is in the name of ", path, "");
            }
            if kind.is_symlink() {
                match fs::read_link(path) {
                    Ok(target) if search.holds(target.as_os_str().as_bytes()) => {
                        findings.hit("a secret value is in the target of the link ", path, "");
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => findings.unchecked("the link ", path, &e),
                }
            } else if kind.is_file() {
                let found = open_listed(path)
                    .and_then(|file| file.map_or(Ok(false), |file| search.holds_stream(file)));
                match found {
                    Ok(true) => findings.hit("a secret value is in the file ", path, ""),
                    Ok(false) => {}
                    Err(e) => findings.unchecked("the file ", path, &e),
                }
            }
        }
    });
    check_processes(processes, &search, secrets_made, &mut findings);
    findings.text(&format!(
        "{secret_values} secret values, {} hits, {} cannot be checked, {} older processes passed over unchecked",
        findings.hits, findings.unchecked, findings.passed_over
    ));
    Ok(findings.report(&redaction))
}

// ---- private-keys -------------------------------------------------------------------------------

/// What `melt dev private-keys` searches.
#[derive(Debug, Clone)]
pub struct KeyCheck {
    pub root: PathBuf,
    /// A file of SHA-256 digests, one in hex on each line, of the key files that may be there.
    pub allow: Option<PathBuf>,
    /// Paths left out besides the default kept directories.
    pub keep: Vec<PathBuf>,
}

/// `melt dev private-keys`. `Err` is a refusal: nothing was searched.
pub fn private_keys(check: &KeyCheck) -> Result<Report, String> {
    let root = directory("--root", &check.root)?;
    let allowed = match &check.allow {
        None => BTreeSet::new(),
        Some(file) => allowed_digests(&fs::read(file).map_err(|e| format!("--allow: {e}"))?),
    };
    let kept = kept_paths(&check.keep);
    let mut findings = Findings::new("melt dev private-keys");
    let no_values = Matcher(None);

    let planted = Control::new(&root).and_then(|control| {
        let keys = control.plant_keys()?;
        Ok((control, keys))
    });
    let (control, keys) = match planted {
        Ok(planted) => planted,
        Err(e) => {
            let after = format!(": {e}");
            findings.failure("cannot plant the positive control under ", &root, &after);
            return Ok(findings.report(&no_values));
        }
    };
    find_controls(
        &root,
        &kept,
        &keys,
        "private key check",
        |path| matches!(key_in(path), Ok(Some(digest)) if !allowed.contains(&digest)),
        &mut findings,
    );
    if let Err(e) = control.remove() {
        let after = format!(": {e}");
        findings.failure("cannot remove the control directory under ", &root, &after);
    }
    if findings.failures > 0 {
        return Ok(findings.report(&no_values));
    }

    walk(&root, &kept, &mut |seen| match seen {
        Seen::Kept(dir) => findings.line("kept, not searched: ", dir, ""),
        Seen::Unreadable(path, e) => findings.unchecked("", path, &e),
        Seen::Entry(path, kind) if kind.is_file() => match key_in(path) {
            Ok(Some(digest)) if !allowed.contains(&digest) => {
                findings.hit("the file ", path, " holds a private key");
            }
            Ok(_) => {}
            Err(e) => findings.unchecked("the file ", path, &e),
        },
        Seen::Entry(..) => {}
    });
    findings.text(&format!(
        "{} hits, {} not checked",
        findings.hits, findings.unchecked
    ));
    Ok(findings.report(&no_values))
}

// ---- the command --------------------------------------------------------------------------------

/// The flags of one command: `--keep` may repeat, every other flag is given once. An argument is never printed back,
/// because a caller may have passed a secret by mistake.
#[derive(Default)]
struct Flags {
    root: Option<PathBuf>,
    secrets: Option<PathBuf>,
    allow: Option<PathBuf>,
    keep: Vec<PathBuf>,
}

fn flags(args: &[String]) -> Option<Flags> {
    let mut flags = Flags::default();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = PathBuf::from(args.next()?);
        let slot = match flag.as_str() {
            "--root" => &mut flags.root,
            "--secrets" => &mut flags.secrets,
            "--allow" => &mut flags.allow,
            "--keep" => {
                flags.keep.push(value);
                continue;
            }
            _ => return None,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    Some(flags)
}

/// The processes the command's `scan` reads: all of the user's. Only a debug build takes [`PROCESSES_HOOK`].
fn processes_of_the_command() -> Result<Processes, String> {
    let mut processes = Processes::of_this_user();
    if cfg!(debug_assertions) {
        if let Some(list) = std::env::var_os(PROCESSES_HOOK) {
            let refusal = || format!("{PROCESSES_HOOK}: not a list of process ids");
            processes.only = Some(process_ids(&list).ok_or_else(refusal)?);
        }
    }
    Ok(processes)
}

/// The check `args` ask for. `None` when they are not a call of either command.
fn run(args: &[String]) -> Option<Result<Report, String>> {
    let (command, rest) = args.split_first()?;
    let flags = flags(rest)?;
    match (command.as_str(), flags.root, flags.secrets, flags.allow) {
        ("scan", Some(root), Some(secrets), None) => {
            Some(processes_of_the_command().and_then(|processes| {
                let empty_values =
                    cfg!(debug_assertions) && std::env::var_os(EMPTY_VALUES_HOOK).is_some();
                scan(
                    &Scan {
                        root,
                        secrets,
                        keep: flags.keep,
                        empty_values,
                    },
                    &processes,
                )
            }))
        }
        ("private-keys", Some(root), None, allow) => Some(private_keys(&KeyCheck {
            root,
            allow,
            keep: flags.keep,
        })),
        _ => None,
    }
}

/// `melt dev scan ...` and `melt dev private-keys ...`, given the words after `dev`. It prints to stderr. Exit 0:
/// everything was checked and nothing leaked. Exit 1: a leak, something not checked, or a missed control. Exit 2: the
/// arguments were refused and nothing was checked.
pub fn cli(args: &[String]) -> ExitCode {
    let mut stderr = io::stderr();
    match run(args) {
        Some(Ok(report)) => {
            for line in &report.lines {
                let _ = writeln!(stderr, "{line}");
            }
            if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Some(Err(refusal)) => {
            let _ = writeln!(stderr, "error: {refusal}");
            ExitCode::from(2)
        }
        None => {
            let _ = writeln!(stderr, "{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
#[path = "dev_leak_tests.rs"]
mod tests;
