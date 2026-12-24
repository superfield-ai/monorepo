//! Git without the Docker group, for the closed-account profile (`daemon.md` §9.5).
//!
//! Plan: flowd-protected-install-on-hosted-platform (forge plan decision 2).
//! Intent: a file the account can write never runs with the Docker group. flowd's clones belong to the account, and git
//! obeys the `config` and the `hooks/` it finds in them. Whoever holds the Docker group can become root and read the
//! receipt key.
//! Approach: `flowd-git.service` runs `flowd git-helper` as the same account with no Docker group. In flowd's unit the
//! first `git` on `PATH` is a link of root's to the flowd program. Called by that name, it runs no git: it hands its
//! arguments, its folder and its three streams to the helper, and ends with git's own exit code ([`relay`]). So every
//! git flowd starts goes there, and no call site can forget it. No helper means no git, never git run here.
//! What a planted file can still do is what any process of the account can do: see `daemon.md` §9.5.
//! Status: implemented, compile only, untested. Only that install makes the link and the unit. Everywhere else flowd is
//! called by its own name, and `git` is git.

use forge_core::inherited_fds;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

/// The folder of root's that comes first on the unit's `PATH`. It holds the link and nothing else.
pub const LINK_DIR: &str = "/usr/local/libexec/flowd";
/// Where the helper listens. The units share the folder.
pub const SOCKET: &str = "/run/flowd/flowd-git.sock";
pub const GIT_UNIT: &str = "flowd-git.service";

/// Where the helper finds git itself. The link is not on it.
const GIT_PATH: &str = "/usr/bin:/bin";
/// What git answers for a fatal error. No caller reads it as an answer to its question.
const FATAL: u8 = 128;
const LOOK: Duration = Duration::from_millis(20);

/// One git call. Its three streams travel beside it as descriptors.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitCall {
    args: Vec<String>,
    dir: PathBuf,
    /// The caller's `GIT_*` variables. No other one is passed on.
    env: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GitEnded {
    code: u8,
}

/// Whether this program was called as `git`.
pub fn called_as_git() -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|name| Path::new(&name).file_name() == Some(OsStr::new("git")))
}

/// Be `git` for the caller.
pub fn relay() -> ExitCode {
    inherited_fds::close_inherited_fds();
    match ask() {
        Ok(code) => ExitCode::from(code),
        Err(why) => {
            eprintln!("fatal: {GIT_UNIT} did not run git: {why}");
            ExitCode::from(FATAL)
        }
    }
}

fn ask() -> Result<u8, String> {
    let text = |s: std::ffi::OsString| {
        s.into_string()
            .map_err(|s| format!("{s:?} is not UTF-8, and flowd sends no such thing"))
    };
    let mut env = Vec::new();
    for (name, value) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            env.push((text(name)?, text(value)?));
        }
    }
    let call = GitCall {
        args: std::env::args_os()
            .skip(1)
            .map(text)
            .collect::<Result<_, _>>()?,
        dir: std::env::current_dir().map_err(|e| format!("the current folder: {e}"))?,
        env,
    };
    let call = serde_json::to_vec(&call).map_err(|e| e.to_string())?;
    let mut stream = forge_uds::connect(Path::new(SOCKET)).map_err(|e| format!("{SOCKET}: {e}"))?;
    require_own_uid(&stream)?;
    let lost = |e: std::io::Error| format!("the helper is gone: {e}");
    // One descriptor for each frame, and each frame is taken before the next is sent.
    for (payload, fd) in [(&call[..], 0), (&[], 1), (&[], 2)] {
        forge_uds::send_fd_frame(&stream, payload, Some(fd as RawFd)).map_err(lost)?;
        stream.read_exact(&mut [0u8; 1]).map_err(lost)?;
    }
    let (answer, _) = forge_uds::recv_fd_frame(&mut stream).map_err(lost)?;
    let ended: GitEnded = serde_json::from_slice(&answer).map_err(|e| e.to_string())?;
    Ok(ended.code)
}

fn require_own_uid(stream: &UnixStream) -> Result<(), String> {
    let peer = crate::peercred::peer_cred(stream).map_err(|e| e.to_string())?;
    let own = crate::secret_delivery::authority_identity().uid;
    if peer.uid == own {
        Ok(())
    } else {
        Err(format!("the other side of {SOCKET} is uid {}", peer.uid))
    }
}

/// `flowd git-helper`: run git for this account until the unit stops.
pub fn serve() -> Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status").map_err(|e| e.to_string())?;
    let docker = crate::selfcheck::gid_of("docker").ok();
    if crate::secret_delivery::authority_identity().uid == 0 || holds_group(&status, docker) {
        return Err("git runs here what a folder of the account says, so this process must hold no Docker group \
             and must not be root"
            .into());
    }
    let socket = Path::new(SOCKET);
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{SOCKET}: {e}"));
        }
        _ => {}
    }
    let listener = forge_uds::bind(socket).map_err(|e| format!("{SOCKET}: {e}"))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{SOCKET}: {e}"))?;
    eprintln!("flowd git-helper: listening on {SOCKET}");
    for stream in listener.incoming() {
        let stream = stream.map_err(|e| format!("{SOCKET}: {e}"))?;
        std::thread::spawn(move || {
            if let Err(why) = run_one(stream) {
                eprintln!("flowd git-helper: {why}");
            }
        });
    }
    Ok(())
}

/// Whether `/proc/<pid>/status` names `group` among the process's groups. No such group is nothing to hold.
pub(crate) fn holds_group(status: &str, group: Option<u32>) -> bool {
    let Some(group) = group.map(|g| g.to_string()) else {
        return false;
    };
    status
        .lines()
        .filter_map(|l| l.strip_prefix("Gid:").or(l.strip_prefix("Groups:")))
        .any(|ids| ids.split_whitespace().any(|id| id == group))
}

fn run_one(mut stream: UnixStream) -> Result<(), String> {
    require_own_uid(&stream)?;
    let mut call = Vec::new();
    let mut streams = Vec::new();
    for at in 0..3 {
        let (payload, file) = match forge_uds::recv_fd_frame(&mut stream) {
            Ok(frame) => frame,
            // flowd's own check at its start only connects.
            Err(e) if at == 0 && e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if at == 0 {
            call = payload;
        }
        streams.push(Stdio::from(file.ok_or("a call came without its streams")?));
        stream.write_all(b"+").map_err(|e| e.to_string())?;
    }
    let call: GitCall = serde_json::from_slice(&call).map_err(|e| e.to_string())?;
    let [stdin, stdout, stderr] =
        <[Stdio; 3]>::try_from(streams).map_err(|_| "a call has three streams")?;
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", GIT_PATH)
        .envs(std::env::var_os("HOME").map(|home| ("HOME", home)))
        .envs(call.env.into_iter().filter(|(k, _)| k.starts_with("GIT_")))
        // A hook in a clone is never flowd's. A clone's own config can still name a program, which then runs here.
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(call.args)
        .current_dir(call.dir)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    let started = command.spawn();
    // The command still holds the caller's pipes.
    drop(command);
    let code = match started {
        Ok(child) => wait_with(child, &stream)?,
        Err(e) => {
            eprintln!("flowd git-helper: git did not start: {e}");
            FATAL
        }
    };
    let ended = serde_json::to_vec(&GitEnded { code }).map_err(|e| e.to_string())?;
    forge_uds::send_fd_frame(&stream, &ended, None).map_err(|e| e.to_string())
}

/// Wait for git. A caller that goes away was killed, so its git is killed too.
fn wait_with(mut child: Child, mut stream: &UnixStream) -> Result<u8, String> {
    stream
        .set_read_timeout(Some(LOOK))
        .map_err(|e| e.to_string())?;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            let code = status.code().or(status.signal().map(|s| 128 + s));
            return Ok(code.and_then(|c| u8::try_from(c).ok()).unwrap_or(FATAL));
        }
        // The caller sends nothing more, so this ends at the timeout or when the caller is gone.
        let gone = match stream.read(&mut [0u8; 1]) {
            Ok(_) => true,
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted
            ),
        };
        if gone {
            if let Ok(group) = i32::try_from(child.id()) {
                // SAFETY: `kill` takes integers. The group is the child's own, and the child is not reaped yet.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
            let _ = child.wait();
            return Err("a caller went away, and its git was stopped".into());
        }
    }
}

/// What flowd proves at its start: `git` is root's link to this program, and the helper in its own unit answers with no
/// Docker group. `root_custody` says that root alone can change a path.
pub(crate) fn check(
    docker: Option<u32>,
    root_custody: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let program = std::fs::read_link("/proc/self/exe").map_err(|e| e.to_string())?;
    let dir = Path::new(LINK_DIR);
    root_custody(dir)?;
    let link = dir.join("git");
    if std::fs::read_link(&link).ok().as_deref() != Some(&program) {
        return Err(format!(
            "{} must be a link to {}",
            link.display(),
            program.display()
        ));
    }
    let stream = connect_soon()?;
    let peer = crate::peercred::peer_cred(&stream).map_err(|e| e.to_string())?;
    let of_peer = |file: &str| {
        let path = format!("/proc/{}/{file}", peer.pid);
        std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))
    };
    let unit = format!("0::/system.slice/{GIT_UNIT}");
    if peer.uid != crate::secret_delivery::authority_identity().uid
        || !of_peer("cgroup")?.lines().any(|l| l == unit)
    {
        return Err(format!("{SOCKET} is not served by {GIT_UNIT}"));
    }
    if holds_group(&of_peer("status")?, docker) {
        return Err(format!("{GIT_UNIT} holds the docker group"));
    }
    Ok(())
}

/// systemd starts the helper first and does not wait until it listens.
fn connect_soon() -> Result<UnixStream, String> {
    let mut left = 50;
    loop {
        match forge_uds::connect(Path::new(SOCKET)) {
            Ok(stream) => return Ok(stream),
            Err(e) if left == 0 => return Err(format!("{SOCKET}: {e}")),
            Err(_) => left -= 1,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
