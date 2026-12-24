//! An interrupted push or fetch leaves a repository consistent (`platform/docs/architecture.md`,
//! "Interrupted pushes and fetches").
//!
//! Every case runs real `git` against the real edge and its real QUIC worker. A TCP relay sits between
//! the Git client and the edge. It counts the bytes in each direction. It breaks the transfer at a chosen
//! byte. There are three ways to break it.
//!
//! - **Client.** The relay closes both sockets. To the edge, the client has vanished.
//! - **Edge.** The relay kills the API process with SIGKILL. Its worker exits with it. The test then
//!   starts a new server on the same data directory.
//! - **QUIC hop.** The relay stops the worker process with SIGSTOP. The edge hears nothing until its QUIC
//!   idle timeout ends the connection. That is how a partition between edge and worker looks. The worker
//!   then resumes. The retry goes through the same edge.
//!
//! A push moves three refs and deletes a fourth in one request. After any break the server holds either
//! every old ref or every new ref. It never holds a mix. `git fsck` passes. No lock file is left. A
//! retry succeeds. A fetch broken at any point leaves every file in the server repository unchanged.
//!
//! Every server runs in its own process group: the API, its worker, and each `git-http-backend` the
//! worker starts. Dropping the server kills the whole group, on every exit path, a panic included. It then
//! asserts that no process of the group survives. The API also dies with the test thread that started it,
//! so a test killed from outside, as by a timeout, leaves no server behind.
//!
//! Only throwaway repositories under a temporary directory are touched, never the checkout's own.
//! Linux only, because it reads /proc and signals processes.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// Bigger than Git's 1 MiB `http.postBuffer`. The push then streams as a chunked request.
const BIG: usize = 4 * 1024 * 1024;
/// Smaller than `http.postBuffer`. The push then goes as one request with a Content-Length.
const SMALL: usize = 256 * 1024;

// ---- processes ----

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "platform-interrupted-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn signal(pid: u32, sig: &str) {
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -s {sig} {pid}"))
        .stderr(Stdio::null())
        .status();
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false)
}

fn children_of(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return out;
    };
    for task in tasks.flatten() {
        if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
            out.extend(
                text.split_whitespace()
                    .filter_map(|p| p.parse::<u32>().ok()),
            );
        }
    }
    out
}

/// Every live process in process group `pgid`, as `pid (name) state`. A process left by a dead parent keeps
/// its group, so this finds an orphan too. Zombies have already exited and are left out.
fn group_members(pgid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in procs.flatten() {
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // `pid (name) state ppid pgrp ...`. The name may hold spaces and parentheses.
        let Some(close) = stat.rfind(") ") else {
            continue;
        };
        let mut fields = stat[close + 2..].split_whitespace();
        let (state, pgrp) = (fields.next(), fields.nth(1));
        if pgrp == Some(&pgid.to_string()) && state != Some("Z") {
            out.push(format!("{} {}", &stat[..=close], state.unwrap_or("")));
        }
    }
    out
}

/// The `git-http-backend` processes in process group `pgid`. The kernel shows the name cut to 15 bytes.
fn backends(pgid: u32) -> Vec<String> {
    group_members(pgid)
        .into_iter()
        .filter(|m| m.contains("(git-http-backen)"))
        .collect()
}

/// Wait up to `secs` seconds for `done`.
fn wait_for(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    done()
}

/// The API process on a data directory, and the worker process it spawned. The API leads its own process
/// group. The worker and every Git process it starts are in that group.
struct Server {
    child: Child,
    port: u16,
    worker: u32,
}

impl Server {
    fn start(data: &Path, log: &Path) -> Server {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", data)
            // The test breaks and retries hundreds of pushes. The push rate cap is not under test here.
            .env("PLATFORM_GIT_PUSH_BURST", "100000")
            .stderr(Stdio::from(log))
            .process_group(0);
        // The API dies with the test thread that started it. A test killed from outside, which runs no
        // drop, then leaves no server. The worker exits with its API and stops its Git processes.
        // SAFETY: the hook makes only async-signal-safe system calls, prctl and getppid, and allocates nothing.
        let test = std::process::id();
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != test {
                    return Err(std::io::Error::other("the test is gone"));
                }
                Ok(())
            });
        }
        let (child, port) = common::spawn_ready(&mut cmd);
        let worker = children_of(child.id())
            .into_iter()
            .find(|p| {
                std::fs::read(format!("/proc/{p}/cmdline"))
                    .map(|c| String::from_utf8_lossy(&c).contains("worker"))
                    .unwrap_or(false)
            })
            .expect("the API runs one worker process");
        Server {
            child,
            port,
            worker,
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The process group of the API, its worker, and every Git process the worker starts.
    fn pgid(&self) -> u32 {
        self.child.id()
    }

    /// Reap an API that was killed, then wait for its worker to leave.
    fn reap(mut self) {
        let _ = self.child.wait();
        let deadline = Instant::now() + Duration::from_secs(60);
        while alive(self.worker) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(self.worker), "the worker exits with its API");
    }
}

impl Drop for Server {
    /// Kill the whole group: the API, a worker that may be stopped, and every `git-http-backend`, even one
    /// whose worker is already dead. Then check that none of them survives.
    fn drop(&mut self) {
        let pgid = self.pgid();
        // SAFETY: kill takes plain integers. The group leader is not reaped yet, so its id names this group.
        unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) };
        // The API is reaped and no member is left. A bounded wait: a survivor fails the test, never hangs it.
        let child = &mut self.child;
        if wait_for(30, || {
            matches!(child.try_wait(), Ok(Some(_))) && group_members(pgid).is_empty()
        }) {
            return;
        }
        let left = group_members(pgid);
        // A second panic while unwinding would abort the test binary and hide the first failure.
        if std::thread::panicking() {
            eprintln!("processes of the server survive it: {left:#?}");
        } else {
            panic!("processes of the server survive it: {left:#?}");
        }
    }
}

/// A push held open in the middle of its body. Its request promises `Content-Length: 100000` and sends
/// 1000 bytes. Git runs `git-http-backend` for it, which then waits for the rest.
fn hold_push(server: &Server, token: &str, name: &str) -> TcpStream {
    let mut sock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    let head = format!(
        "POST /git/acme/{name}.git/git-receive-pack HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/x-git-receive-pack-request\r\n\
         Content-Length: 100000\r\n\r\n"
    );
    sock.write_all(head.as_bytes()).unwrap();
    sock.write_all(&[b'0'; 1000]).unwrap();
    let pgid = server.pgid();
    assert!(
        wait_for(30, || !backends(pgid).is_empty()),
        "the held push started no git-http-backend: {:#?}",
        group_members(pgid)
    );
    sock
}

/// A server with one empty repository, `held`, and a token that may push to it.
fn held_server(data: &Path, log: &Path) -> (Server, String) {
    let server = Server::start(data, log);
    let token = mint(&server.base());
    create_repo(&server.base(), &token, "held");
    (server, token)
}

fn post(url: &str, bearer: &str, body: &str) -> (u16, String) {
    match ureq::post(url)
        .set("Authorization", &format!("Bearer {bearer}"))
        .set("Content-Type", "application/json")
        .send_string(body)
    {
        Ok(r) | Err(ureq::Error::Status(_, r)) => (r.status(), r.into_string().unwrap()),
        Err(e) => panic!("POST {url}: {e}"),
    }
}

/// A development token with every repository scope, minted with the bootstrap token.
fn mint(base: &str) -> String {
    let (status, body) = post(
        &format!("{base}/v1/tokens"),
        TOKEN,
        r#"{"sub":"interrupted","scopes":["repo:create","git:read","git:write"]}"#,
    );
    assert_eq!(status, 201, "{body}");
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    doc["token"].as_str().unwrap().to_string()
}

fn create_repo(base: &str, token: &str, name: &str) {
    let (status, body) = post(
        &format!("{base}/v1/repos"),
        token,
        &format!(r#"{{"owner":"acme","name":"{name}"}}"#),
    );
    assert_eq!(status, 201, "{body}");
}

// ---- git, against throwaway repositories only ----

fn git(token: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    // A stalled transfer gives up after a while. A broken case then fails instead of hanging.
    cmd.args(["-c", "http.lowSpeedLimit=1", "-c", "http.lowSpeedTime=120"])
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Every ref under `prefixes`, by name, with the object it points at. Symbolic refs are left out.
fn refs(repo: &Path, prefixes: &[&str]) -> BTreeMap<String, String> {
    let mut args = vec![
        "-C",
        s(repo),
        "for-each-ref",
        "--format=%(refname) %(objectname) %(symref)",
    ];
    args.extend_from_slice(prefixes);
    git_ok(None, &args)
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (name, oid, symref) = (f.next()?, f.next()?, f.next().unwrap_or(""));
            symref
                .is_empty()
                .then(|| (name.to_string(), oid.to_string()))
        })
        .collect()
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A local repository holding both states of the remote.
///
/// Before: `main` at A, `feature` at F1, `old` at O. After: `main` at B, which adds `size` random bytes,
/// `feature` at F2, a tag `v2` at B, and no `old`. The local branches and tags hold the after
/// state. One `push --prune` of them moves every ref at once. It is safe to repeat.
struct Fixture {
    repo: PathBuf,
    a: String,
    f1: String,
    o: String,
    b: String,
    f2: String,
}

impl Fixture {
    fn new(dir: &Path, size: usize) -> Fixture {
        let repo = dir.join(format!("fixture-{size}"));
        let r = s(&repo).to_string();
        git_ok(None, &["init", "-q", "-b", "main", &r]);
        let commit = |file: &str, bytes: &[u8]| -> String {
            std::fs::write(repo.join(file), bytes).unwrap();
            git_ok(None, &["-C", &r, "add", file]);
            git_ok(None, &["-C", &r, "commit", "-qm", file]);
            git_ok(None, &["-C", &r, "rev-parse", "HEAD"])
                .trim()
                .to_string()
        };
        let a = commit("README.md", b"a\n");
        git_ok(None, &["-C", &r, "checkout", "-q", "-b", "feature"]);
        let f1 = commit("feature.txt", b"f1\n");
        let f2 = commit("feature.txt", b"f2\n");
        git_ok(None, &["-C", &r, "checkout", "-q", "-b", "old", &a]);
        let o = commit("old.txt", b"old\n");
        git_ok(None, &["-C", &r, "checkout", "-q", "main"]);
        // Random bytes do not compress. The pack is as big as the file.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ size as u64;
        let noise: Vec<u8> = (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let b = commit("noise.bin", &noise);
        git_ok(None, &["-C", &r, "tag", "v2", &b]);
        // `old` leaves the branch list. It stays reachable for the before state.
        git_ok(None, &["-C", &r, "update-ref", "refs/keep/old", &o]);
        git_ok(None, &["-C", &r, "branch", "-q", "-D", "old"]);
        Fixture {
            repo,
            a,
            f1,
            o,
            b,
            f2,
        }
    }

    fn before(&self) -> BTreeMap<String, String> {
        map(&[
            ("refs/heads/feature", &self.f1),
            ("refs/heads/main", &self.a),
            ("refs/heads/old", &self.o),
        ])
    }

    fn after(&self) -> BTreeMap<String, String> {
        map(&[
            ("refs/heads/feature", &self.f2),
            ("refs/heads/main", &self.b),
            ("refs/tags/v2", &self.b),
        ])
    }

    fn push_before(&self, token: &str, url: &str) {
        let (a, f1, o) = (
            format!("{}:refs/heads/main", self.a),
            format!("{}:refs/heads/feature", self.f1),
            format!("{}:refs/heads/old", self.o),
        );
        git_ok(
            Some(token),
            &["-C", s(&self.repo), "push", "-q", url, &a, &f1, &o],
        );
    }

    fn push_after(&self, token: &str, url: &str) -> Output {
        git(
            Some(token),
            &[
                "-C",
                s(&self.repo),
                "push",
                "-q",
                "--prune",
                url,
                "refs/heads/*:refs/heads/*",
                "refs/tags/*:refs/tags/*",
            ],
        )
    }
}

/// A fetch that updates remote-tracking branches and tags, safe to repeat.
fn fetch(token: &str, client: &Path, url: &str) -> Output {
    git(
        Some(token),
        &[
            "-C",
            s(client),
            "fetch",
            "-q",
            "--no-auto-gc",
            url,
            "+refs/heads/*:refs/remotes/origin/*",
            "+refs/tags/*:refs/tags/*",
        ],
    )
}

fn client_refs(client: &Path) -> BTreeMap<String, String> {
    refs(client, &["refs/remotes/origin", "refs/tags"])
}

// ---- the relay that breaks a transfer ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dir {
    /// Client to edge: the request.
    Up,
    /// Edge to client: the response.
    Down,
}

type Action = Box<dyn FnOnce() + Send>;

/// Where a transfer breaks.
#[derive(Clone, Copy, Debug)]
enum At {
    /// After this many bytes in this direction.
    Byte(Dir, u64),
    /// Right after the last byte of a chunked request body: the first upstream read, past this many bytes,
    /// that ends with the chunked terminator. Chunk framing varies by a few bytes from run to run. A
    /// fixed byte count cannot name this point.
    ChunkedEnd(u64),
    /// Just before the chunked terminator that ends a response, past this many bytes. The client gets every
    /// byte the server wrote except the terminator. It never sees the response end.
    ResponseEnd(u64),
}

struct Rule {
    at: At,
    action: Option<Action>,
    /// Close every socket once the action has run.
    cut: bool,
}

#[derive(Default)]
struct Relayed {
    up: u64,
    down: u64,
    rule: Option<Rule>,
    fired: bool,
    cut: bool,
    sockets: Vec<TcpStream>,
}

struct Relay {
    port: u16,
    state: Arc<Mutex<Relayed>>,
}

impl Relay {
    fn new(target: u16, rule: Option<Rule>) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(Relayed {
            rule,
            ..Relayed::default()
        }));
        let st = state.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                if st.lock().unwrap().cut {
                    continue;
                }
                let Ok(server) = TcpStream::connect(("127.0.0.1", target)) else {
                    continue;
                };
                {
                    let mut g = st.lock().unwrap();
                    g.sockets.push(client.try_clone().unwrap());
                    g.sockets.push(server.try_clone().unwrap());
                }
                let (c2, s2) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                let (a, b) = (st.clone(), st.clone());
                std::thread::spawn(move || pump(client, server, Dir::Up, a));
                std::thread::spawn(move || pump(s2, c2, Dir::Down, b));
            }
        });
        Relay { port, state }
    }

    fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/git/acme/{name}.git", self.port)
    }

    fn totals(&self) -> (u64, u64) {
        let g = self.state.lock().unwrap();
        (g.up, g.down)
    }

    fn fired(&self) -> bool {
        self.state.lock().unwrap().fired
    }
}

fn cut_all(state: &Mutex<Relayed>) {
    let mut g = state.lock().unwrap();
    g.cut = true;
    for sock in g.sockets.drain(..) {
        let _ = sock.shutdown(Shutdown::Both);
    }
}

/// Copy one direction. The byte count and the rule are decided under the lock. The write happens
/// outside it. A slow reader in one direction then never blocks the other.
fn pump(mut from: TcpStream, mut to: TcpStream, dir: Dir, state: Arc<Mutex<Relayed>>) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let (send, action, fire, cut) = {
            let mut g = state.lock().unwrap();
            if g.cut {
                return;
            }
            let count = if dir == Dir::Up { g.up } else { g.down };
            let mut send = n;
            let mut fire = false;
            if let Some(rule) = g.rule.as_ref().filter(|_| !g.fired) {
                let reached = count + n as u64;
                match rule.at {
                    At::Byte(d, at) if d == dir && reached >= at => {
                        send = (at - count) as usize;
                        fire = true;
                    }
                    At::ChunkedEnd(past)
                        if dir == Dir::Up
                            && reached >= past
                            && buf[..n].ends_with(b"0\r\n\r\n") =>
                    {
                        fire = true;
                    }
                    At::ResponseEnd(past)
                        if dir == Dir::Down
                            && reached >= past
                            && buf[..n].ends_with(b"0\r\n\r\n") =>
                    {
                        send = n - 5;
                        fire = true;
                    }
                    _ => {}
                }
            }
            let counted = if fire && !g.rule.as_ref().unwrap().cut {
                n
            } else {
                send
            };
            if dir == Dir::Up {
                g.up += counted as u64;
            } else {
                g.down += counted as u64;
            }
            let (action, cut) = if fire {
                g.fired = true;
                let rule = g.rule.as_mut().unwrap();
                (rule.action.take(), rule.cut)
            } else {
                (None, false)
            };
            (send, action, fire, cut)
        };
        if send > 0 && to.write_all(&buf[..send]).is_err() {
            break;
        }
        if fire {
            if let Some(action) = action {
                action();
            }
            if cut {
                cut_all(&state);
                return;
            }
            if n > send && to.write_all(&buf[send..n]).is_err() {
                break;
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

// ---- the server repository on disk ----

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Every file in the repository with the SHA-256 of its content.
fn snapshot(repo: &Path) -> BTreeMap<String, String> {
    let mut files = Vec::new();
    walk(repo, &mut files);
    files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(repo).unwrap().to_string_lossy().into_owned();
            let digest = Sha256::digest(std::fs::read(&p).unwrap_or_default());
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            (rel, hex)
        })
        .collect()
}

/// Wait until no process works inside `repo`. A `git receive-pack` or `upload-pack` left running by a
/// broken transfer finishes before the repository is judged.
fn wait_quiet(repo: &Path) {
    let repo = repo.canonicalize().unwrap();
    // Each process working in the repository, with its parent and its command line.
    let busy = || -> Vec<String> {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter(|e| {
                std::fs::read_link(e.path().join("cwd"))
                    .map(|cwd| cwd.starts_with(&repo))
                    .unwrap_or(false)
            })
            .map(|e| {
                let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
                let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
                let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
                format!("{stat} :: {cmd}")
            })
            .collect()
    };
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut quiet_since: Option<Instant> = None;
    while Instant::now() < deadline {
        if !busy().is_empty() {
            quiet_since = None;
        } else if quiet_since.get_or_insert_with(Instant::now).elapsed()
            >= Duration::from_millis(500)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "a Git process is still running in {}: {:#?}",
        repo.display(),
        busy()
    );
}

/// The repository is whole. No lock file is left. `git fsck` finds every object that every ref needs.
fn assert_whole(repo: &Path) {
    let mut files = Vec::new();
    walk(repo, &mut files);
    let locks: Vec<_> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|x| x == "lock"))
        .collect();
    assert!(locks.is_empty(), "lock files left behind: {locks:?}");
    git_ok(
        None,
        &["-C", s(repo), "fsck", "--no-progress", "--no-dangling"],
    );
}

// ---- one environment per test ----

#[derive(Clone, Copy, Debug)]
enum Breaker {
    Client,
    Edge,
    Hop,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Expect {
    /// Every ref is unchanged.
    Before,
    /// Every ref is updated.
    After,
    /// One or the other, never a mix.
    Either,
}

struct Env {
    tmp: TempDir,
    data: PathBuf,
    log: PathBuf,
    server: Option<Server>,
    token: String,
    fixture: Fixture,
    cases: usize,
}

impl Drop for Env {
    /// The server goes first, while its temporary directory still exists. No Git process is left working
    /// in a deleted directory.
    fn drop(&mut self) {
        self.server.take();
    }
}

impl Env {
    fn new(tag: &str, size: usize) -> Env {
        let tmp = TempDir::new(tag);
        let data = tmp.0.join("data");
        let log = tmp.0.join("server.log");
        let server = Server::start(&data, &log);
        let token = mint(&server.base());
        let fixture = Fixture::new(&tmp.0, size);
        Env {
            tmp,
            data,
            log,
            server: Some(server),
            token,
            fixture,
            cases: 0,
        }
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn url(&self, name: &str) -> String {
        format!("{}/git/acme/{name}.git", self.server().base())
    }

    fn repo(&self, name: &str) -> PathBuf {
        self.data.join(format!("repos/acme/{name}.git"))
    }

    /// A new repository on the server, already in the before state.
    fn fresh(&mut self) -> String {
        self.cases += 1;
        let name = format!("case{:03}", self.cases);
        create_repo(&self.server().base(), &self.token, &name);
        self.fixture.push_before(&self.token, &self.url(&name));
        name
    }

    /// A clone of `name` in the before state, then the server moved to the after state.
    fn fetch_setup(&mut self) -> (String, PathBuf) {
        let name = self.fresh();
        let client = self.tmp.0.join(format!("{name}-client"));
        git_ok(
            Some(&self.token),
            &["clone", "-q", &self.url(&name), s(&client)],
        );
        let out = self.fixture.push_after(&self.token, &self.url(&name));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (name, client)
    }

    fn fetch_before(&self) -> BTreeMap<String, String> {
        let f = &self.fixture;
        map(&[
            ("refs/remotes/origin/feature", &f.f1),
            ("refs/remotes/origin/main", &f.a),
            ("refs/remotes/origin/old", &f.o),
        ])
    }

    fn fetch_after(&self) -> BTreeMap<String, String> {
        let f = &self.fixture;
        map(&[
            ("refs/remotes/origin/feature", &f.f2),
            ("refs/remotes/origin/main", &f.b),
            ("refs/remotes/origin/old", &f.o),
            ("refs/tags/v2", &f.b),
        ])
    }

    /// Bytes each way for an unbroken push and an unbroken fetch.
    fn measure(&mut self) -> ((u64, u64), (u64, u64)) {
        let name = self.fresh();
        let relay = Relay::new(self.server().port, None);
        let out = self.fixture.push_after(&self.token, &relay.url(&name));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let push = relay.totals();
        let (name, client) = self.fetch_setup();
        let relay = Relay::new(self.server().port, None);
        let out = fetch(&self.token, &client, &relay.url(&name));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (push, relay.totals())
    }

    /// The rule that breaks the transfer at byte `at` going `dir`.
    fn rule(&self, breaker: Breaker, at: At) -> Rule {
        let (api, worker) = (self.server().child.id(), self.server().worker);
        let (action, cut): (Action, bool) = match breaker {
            Breaker::Client => (Box::new(|| {}), true),
            Breaker::Edge => (Box::new(move || signal(api, "KILL")), true),
            Breaker::Hop => (Box::new(move || signal(worker, "STOP")), false),
        };
        Rule {
            at,
            action: Some(action),
            cut,
        }
    }

    /// Put the system back after a break: a new server after an edge death, a resumed worker after a hop
    /// partition.
    fn recover(&mut self, breaker: Breaker) {
        match breaker {
            Breaker::Client => {}
            Breaker::Edge => {
                self.server.take().unwrap().reap();
                self.server = Some(Server::start(&self.data, &self.log));
            }
            Breaker::Hop => signal(self.server().worker, "CONT"),
        }
    }

    /// Break a push of the after state at byte `at` going `dir`. Check the server, then retry.
    fn push_case(&mut self, breaker: Breaker, at: At, expect: Expect) {
        let name = self.fresh();
        let repo = self.repo(&name);
        let relay = Relay::new(self.server().port, Some(self.rule(breaker, at)));
        let out = self.fixture.push_after(&self.token, &relay.url(&name));
        let case = format!("{breaker:?} break of a push at {at:?}");
        assert!(relay.fired(), "{case}: the transfer ended before the break");
        assert!(
            !out.status.success(),
            "{case}: the client must see the break"
        );
        self.recover(breaker);
        wait_quiet(&repo);
        assert_whole(&repo);
        let now = refs(&repo, &[]);
        let (before, after) = (self.fixture.before(), self.fixture.after());
        let state = if now == before {
            Expect::Before
        } else if now == after {
            Expect::After
        } else {
            panic!("{case}: refs are partly updated: {now:#?}");
        };
        eprintln!("{case}: {state:?}");
        assert!(
            expect == Expect::Either || expect == state,
            "{case}: expected {expect:?}, found {state:?}"
        );
        // The retry succeeds and lands the after state. A new clone reads it back whole.
        let out = self.fixture.push_after(&self.token, &self.url(&name));
        assert!(
            out.status.success(),
            "{case}: the retry failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(refs(&repo, &[]), after, "{case}: after the retry");
        assert_whole(&repo);
        let copy = self.tmp.0.join(format!("{name}-copy"));
        git_ok(
            Some(&self.token),
            &["clone", "-q", &self.url(&name), s(&copy)],
        );
        let head = git_ok(None, &["-C", s(&copy), "rev-parse", "HEAD"]);
        assert_eq!(head.trim(), self.fixture.b, "{case}: the clone");
    }

    /// Break a fetch of the after state at byte `at` going `dir`. The server must not change at all.
    fn fetch_case(&mut self, breaker: Breaker, at: At) {
        let (name, client) = self.fetch_setup();
        let repo = self.repo(&name);
        wait_quiet(&repo);
        let snap = snapshot(&repo);
        let relay = Relay::new(self.server().port, Some(self.rule(breaker, at)));
        let out = fetch(&self.token, &client, &relay.url(&name));
        let case = format!("{breaker:?} break of a fetch at {at:?}");
        assert!(relay.fired(), "{case}: the transfer ended before the break");
        // A protocol v2 client stops reading at the flush packet that ends its answer. A break that only
        // withholds the chunk terminator after that packet may go unseen. The client then has every byte.
        if !matches!(at, At::ResponseEnd(_)) {
            assert!(
                !out.status.success(),
                "{case}: the client must see the break"
            );
        }
        self.recover(breaker);
        wait_quiet(&repo);
        assert_eq!(
            snapshot(&repo),
            snap,
            "{case}: the server repository changed"
        );
        assert_whole(&repo);
        let now = client_refs(&client);
        assert!(
            now == self.fetch_before() || now == self.fetch_after(),
            "{case}: the client's refs are partly updated: {now:#?}"
        );
        git_ok(
            None,
            &["-C", s(&client), "fsck", "--no-progress", "--no-dangling"],
        );
        let out = fetch(&self.token, &client, &self.url(&name));
        assert!(
            out.status.success(),
            "{case}: the retry failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(client_refs(&client), self.fetch_after(), "{case}");
        assert_eq!(
            snapshot(&repo),
            snap,
            "{case}: the retry changed the server"
        );
    }
}

fn up(total: u64, percent: u64) -> At {
    At::Byte(Dir::Up, total * percent / 100)
}

fn down(total: u64, percent: u64) -> At {
    At::Byte(Dir::Down, total * percent / 100)
}

/// Right after the whole push request has gone through, before any of the server's answer.
fn request_end(size: usize, total: u64) -> At {
    if size > SMALL {
        At::ChunkedEnd(total * 90 / 100)
    } else {
        // A Content-Length body is the same size every run.
        At::Byte(Dir::Up, total)
    }
}

/// The client vanishes during the request, while the server applies it, and during the response.
fn client_breaks_pushes(size: usize) {
    let mut env = Env::new("client-push", size);
    let ((u, d), _) = env.measure();
    for percent in [1, 25, 50, 75, 95] {
        env.push_case(Breaker::Client, up(u, percent), Expect::Before);
    }
    // The request is nearly through: the last byte of a Content-Length body, or the last chunks of a
    // chunked one, whose framing varies by some bytes from run to run.
    let near = if size > SMALL { u - 4096 } else { u - 1 };
    env.push_case(Breaker::Client, At::Byte(Dir::Up, near), Expect::Before);
    // The whole request is through. The server may already be applying it.
    env.push_case(Breaker::Client, request_end(size, u), Expect::Either);
    // Inside the ref advertisement: the client never sends the request.
    env.push_case(Breaker::Client, At::Byte(Dir::Down, 100), Expect::Before);
    // The end of the final report: the server wrote it after it applied every ref.
    env.push_case(Breaker::Client, At::ResponseEnd(d - 100), Expect::After);
}

#[test]
fn a_streamed_push_broken_by_the_client_moves_every_ref_or_none() {
    client_breaks_pushes(BIG);
}

#[test]
fn a_buffered_push_broken_by_the_client_moves_every_ref_or_none() {
    client_breaks_pushes(SMALL);
}

#[test]
fn a_fetch_broken_by_the_client_changes_nothing_on_the_server() {
    let mut env = Env::new("client-fetch", BIG);
    let (_, (u, d)) = env.measure();
    env.fetch_case(Breaker::Client, up(u, 50));
    for percent in [1, 25, 50, 75, 95] {
        env.fetch_case(Breaker::Client, down(d, percent));
    }
    // Every byte of the pack, without the end of the response. The edge frames a pack in chunks as they
    // come off the QUIC stream. Its length varies by kilobytes from run to run.
    env.fetch_case(Breaker::Client, At::ResponseEnd(d * 9 / 10));
}

#[test]
fn a_push_broken_by_the_edge_dying_moves_every_ref_or_none() {
    let mut env = Env::new("edge-push", BIG);
    let ((u, d), _) = env.measure();
    env.push_case(Breaker::Edge, up(u, 50), Expect::Before);
    env.push_case(Breaker::Edge, request_end(BIG, u), Expect::Either);
    env.push_case(Breaker::Edge, At::ResponseEnd(d - 100), Expect::After);
}

#[test]
fn a_fetch_broken_by_the_edge_dying_changes_nothing_on_the_server() {
    let mut env = Env::new("edge-fetch", BIG);
    let (_, (_, d)) = env.measure();
    env.fetch_case(Breaker::Edge, down(d, 50));
}

#[test]
fn a_push_broken_on_the_quic_hop_mid_request_moves_no_ref() {
    let mut env = Env::new("hop-push-mid", BIG);
    let ((u, _), _) = env.measure();
    env.push_case(Breaker::Hop, up(u, 50), Expect::Before);
}

#[test]
fn a_push_broken_on_the_quic_hop_after_the_request_moves_every_ref_or_none() {
    let mut env = Env::new("hop-push-end", BIG);
    let ((u, _), _) = env.measure();
    env.push_case(Breaker::Hop, request_end(BIG, u), Expect::Either);
}

#[test]
fn a_fetch_broken_on_the_quic_hop_changes_nothing_on_the_server() {
    let mut env = Env::new("hop-fetch", BIG);
    let (_, (_, d)) = env.measure();
    env.fetch_case(Breaker::Hop, down(d, 50));
}

/// The worker is killed outright in the middle of a push body, as a test's cleanup kills a stopped worker.
/// Its `git-http-backend` then sees its stdin end short of the `Content-Length`. Git 2.43 spins on that at
/// full CPU, forever, unless the kernel kills it with the worker.
#[test]
fn a_git_backend_dies_with_its_worker() {
    let tmp = TempDir::new("backend-dies");
    let (server, token) = held_server(&tmp.0.join("data"), &tmp.0.join("server.log"));
    let _push = hold_push(&server, &token, "held");
    signal(server.worker, "STOP");
    signal(server.worker, "KILL");
    let pgid = server.pgid();
    assert!(
        wait_for(10, || backends(pgid).is_empty()),
        "git-http-backend survives its worker: {:#?}",
        backends(pgid)
    );
}

/// A test that panics in the middle of a push, with its worker stopped, leaves no Git process behind.
#[test]
fn no_git_backend_survives_a_test_that_panics_mid_push() {
    let tmp = TempDir::new("panics");
    let (data, log) = (tmp.0.join("data"), tmp.0.join("server.log"));
    let pgid = Arc::new(Mutex::new(None));
    let seen = pgid.clone();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let (server, token) = held_server(&data, &log);
        *seen.lock().unwrap() = Some(server.pgid());
        let _push = hold_push(&server, &token, "held");
        // A stopped worker never reads the end of its stdin. Only a kill stops it.
        signal(server.worker, "STOP");
        panic!("a deliberate failure, in the middle of a push");
    }));
    assert!(failed.is_err());
    let pgid = pgid.lock().unwrap().expect("the server started");
    assert!(
        group_members(pgid).is_empty(),
        "processes of the server survive the panic: {:#?}",
        group_members(pgid)
    );
}

/// A test killed from outside, as by a timeout, runs no drop. Its thread ends and its server must go with
/// it, Git processes included. The thread here forgets its server, as a killed test would.
#[test]
fn no_git_backend_survives_a_test_killed_mid_push() {
    let tmp = TempDir::new("killed");
    let (data, log) = (tmp.0.join("data"), tmp.0.join("server.log"));
    let pgid = std::thread::spawn(move || {
        let (server, token) = held_server(&data, &log);
        let pgid = server.pgid();
        std::mem::forget(hold_push(&server, &token, "held"));
        std::mem::forget(server);
        pgid
    })
    .join()
    .unwrap();
    assert!(
        wait_for(30, || group_members(pgid).is_empty()),
        "processes of the server survive its test thread: {:#?}",
        group_members(pgid)
    );
}
