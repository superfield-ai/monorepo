//! Running an external program safely (blueprint WORKER-X-006, WORKER-D-004, IMPL-WORKER-RS-012, IMPL-TQ-RS-004).
//!
//! The program and its arguments are separate strings, so nothing is ever parsed by a shell and an argument
//! containing `;` or `$(...)` is just text. Shells are refused outright: a worker image has none, and a shell
//! is how injection happens. Every run has a timeout that kills the child, and output is capped.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "fish",
    "rbash",
    "ksh93",
    "mksh",
    "yash",
    "posh",
    "sh.exe",
    "bash.exe",
    "busybox",
    "env",
    "xargs",
    "nohup",
    "timeout",
    "find",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
];

#[derive(Debug)]
pub enum SpawnError {
    /// The program is a shell, or its name is malformed.
    Refused(&'static str),
    Io(std::io::Error),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::Refused(m) => write!(f, "refused: {m}"),
            SpawnError::Io(e) => write!(f, "spawn failed: {e}"),
        }
    }
}

impl std::error::Error for SpawnError {}

#[derive(Debug, PartialEq, Eq)]
pub struct Output {
    /// `None` when the process was killed by the timeout or a signal.
    pub status: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True if output past the cap was discarded.
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub timeout: Duration,
    /// Most bytes kept from each of stdout and stderr.
    pub max_output: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            timeout: Duration::from_secs(60),
            max_output: 1024 * 1024,
        }
    }
}

fn refuse_shells(program: &str) -> Result<(), SpawnError> {
    if program.is_empty() || program.contains('\0') {
        return Err(SpawnError::Refused("empty or malformed program name"));
    }
    let base = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    if SHELLS.contains(&base.as_str()) {
        return Err(SpawnError::Refused("a worker never runs a shell"));
    }
    Ok(())
}

fn read_capped(
    mut r: impl Read + Send + 'static,
    cap: usize,
) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let (mut kept, mut truncated, mut buf) = (Vec::new(), false, [0u8; 8192]);
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                    truncated |= n > room;
                }
            }
        }
        (kept, truncated)
    })
}

fn join_before(
    reader: std::thread::JoinHandle<(Vec<u8>, bool)>,
    deadline: Instant,
) -> (Vec<u8>, bool) {
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return (Vec::new(), true);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    reader.join().unwrap_or_default()
}

fn kill_group(pid: u32) {
    if let Ok(group) = i32::try_from(pid) {
        // The child starts a new process group, so a negative id reaches descendants still holding its pipes.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// Run `program args...` with `stdin`, killing it if it outlives the timeout. The environment is cleared
/// except for the variables named in `env`, so a worker's own secrets do not leak into a child.
/// Use an absolute program path when the executable is not in the platform's default search path;
/// a bare name is not looked up using the parent's `PATH` after `env_clear`.
pub fn run(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    stdin: &[u8],
    limits: &Limits,
) -> Result<Output, SpawnError> {
    refuse_shells(program)?;
    if args.iter().any(|a| a.contains('\0')) {
        return Err(SpawnError::Refused("argument contains a NUL byte"));
    }
    let mut cmd = Command::new(program);
    cmd.args(args)
        .process_group(0)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(SpawnError::Io)?;
    if let Some(mut si) = child.stdin.take() {
        let data = stdin.to_vec();
        // A child that never reads stdin must not block us, so write from a thread.
        std::thread::spawn(move || {
            let _ = si.write_all(&data);
        });
    }
    let out = read_capped(child.stdout.take().expect("piped"), limits.max_output);
    let err = read_capped(child.stderr.take().expect("piped"), limits.max_output);
    let started = Instant::now();
    let deadline = started
        .checked_add(limits.timeout)
        .unwrap_or(started + Duration::from_secs(365 * 86_400));
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(s)) => break (s.code(), false),
            Ok(None) if Instant::now() >= deadline => {
                kill_group(child.id());
                let _ = child.wait();
                break (None, true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                kill_group(child.id());
                let _ = child.wait();
                return Err(SpawnError::Io(e));
            }
        }
    };
    if !out.is_finished() || !err.is_finished() {
        kill_group(child.id());
    }
    let (stdout, t1) = join_before(out, deadline);
    let (stderr, t2) = join_before(err, deadline);
    Ok(Output {
        status,
        timed_out,
        stdout,
        stderr,
        truncated: t1 || t2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick() -> Limits {
        Limits {
            timeout: Duration::from_secs(10),
            max_output: 1024,
        }
    }

    #[test]
    fn runs_a_program_and_captures_output_and_status() {
        let o = run("echo", &["hello", "world"], &[], b"", &quick()).unwrap();
        assert_eq!(
            (o.status, o.timed_out, o.stdout.as_slice()),
            (Some(0), false, &b"hello world\n"[..])
        );
        let f = run("false", &[], &[], b"", &quick()).unwrap();
        assert_eq!(f.status, Some(1));
    }

    #[test]
    fn arguments_are_never_interpreted() {
        let hostile = "a; touch /tmp/melt-should-not-exist $(id) `id` | cat && echo pwned";
        let o = run("echo", &[hostile], &[], b"", &quick()).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim_end(),
            hostile,
            "the whole string arrives as one literal argument"
        );
        assert!(!Path::new("/tmp/melt-should-not-exist").exists());
    }

    #[test]
    fn shells_are_refused_however_they_are_spelled() {
        for p in [
            "sh",
            "bash",
            "/bin/sh",
            "/usr/bin/bash",
            "BASH",
            "dash",
            "zsh",
            "busybox",
            "./sh",
            "powershell",
            "cmd.exe",
            "env",
            "xargs",
            "nohup",
            "timeout",
            "find",
            "rbash",
            "mksh",
            "python3",
        ] {
            assert!(
                matches!(
                    run(p, &["-c", "echo hi"], &[], b"", &quick()),
                    Err(SpawnError::Refused(_))
                ),
                "{p}"
            );
        }
        assert!(matches!(
            run("", &[], &[], b"", &quick()),
            Err(SpawnError::Refused(_))
        ));
        assert!(matches!(
            run("echo", &["a\0b"], &[], b"", &quick()),
            Err(SpawnError::Refused(_))
        ));
    }

    #[test]
    fn stdin_reaches_the_child() {
        let o = run("cat", &[], &[], b"from stdin", &quick()).unwrap();
        assert_eq!(o.stdout, b"from stdin");
    }

    #[test]
    fn a_child_that_outlives_the_timeout_is_killed() {
        let started = Instant::now();
        let o = run(
            "sleep",
            &["30"],
            &[],
            b"",
            &Limits {
                timeout: Duration::from_millis(300),
                max_output: 1024,
            },
        )
        .unwrap();
        assert!(o.timed_out && o.status.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the kill was prompt"
        );
    }

    #[test]
    fn a_descendant_holding_output_pipes_cannot_extend_the_timeout() {
        let start = Instant::now();
        let executable = std::env::current_exe().unwrap();
        let output = run(
            executable.to_str().unwrap(),
            &[
                "--exact",
                "spawn::tests::descendant_pipe_holder_helper",
                "--nocapture",
            ],
            &[("MELT_SPAWN_DESCENDANT_HELPER", "1")],
            b"",
            &Limits {
                timeout: Duration::from_millis(100),
                max_output: 1024,
            },
        )
        .unwrap();
        assert_eq!(output.status, Some(0));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    #[allow(clippy::zombie_processes)] // The test needs a descendant that outlives its parent and keeps the pipe open.
    fn descendant_pipe_holder_helper() {
        if std::env::var_os("MELT_SPAWN_DESCENDANT_HELPER").is_some() {
            Command::new("/bin/sleep")
                .arg("2")
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
        }
    }

    #[test]
    fn a_child_that_ignores_stdin_cannot_block_us() {
        let big = vec![b'x'; 4 * 1024 * 1024];
        let o = run("true", &[], &[], &big, &quick()).unwrap();
        assert_eq!(o.status, Some(0));
    }

    #[test]
    fn output_is_capped_and_the_child_is_still_reaped() {
        let o = run(
            "head",
            &["-c", "100000", "/dev/zero"],
            &[],
            b"",
            &Limits {
                timeout: Duration::from_secs(10),
                max_output: 100,
            },
        )
        .unwrap();
        assert_eq!(o.stdout.len(), 100);
        assert!(o.truncated);
        assert_eq!(o.status, Some(0));
    }

    #[test]
    fn the_environment_is_cleared_except_what_is_passed() {
        // `printenv NAME` prints one variable and exits 1 if it is unset. Dumping the whole environment would hit
        // the output cap on a host with a large one, and a leak past the cap would go unseen. The test runs in a child
        // test process that has MELT_TEST_SECRET in its own environment.
        if !melt_runtime::testchild::in_child(|c| {
            c.env("MELT_TEST_SECRET", "leak-me");
        }) {
            return;
        }
        let leaked = run(
            "printenv",
            &["MELT_TEST_SECRET"],
            &[("ALLOWED", "yes")],
            b"",
            &quick(),
        )
        .unwrap();
        assert_eq!(
            leaked.status,
            Some(1),
            "the parent's variable must not reach the child: {:?}",
            String::from_utf8_lossy(&leaked.stdout)
        );
        assert!(leaked.stdout.is_empty());
        let passed = run(
            "printenv",
            &["ALLOWED"],
            &[("ALLOWED", "yes")],
            b"",
            &quick(),
        )
        .unwrap();
        assert_eq!(
            (passed.status, passed.stdout.as_slice()),
            (Some(0), &b"yes\n"[..]),
            "an explicitly passed variable does arrive"
        );
        let path = run("printenv", &["PATH"], &[], b"", &quick()).unwrap();
        assert_eq!(path.status, Some(1), "even PATH is not inherited, so the program must be named by path or be found via the parent lookup");
    }

    #[test]
    fn a_missing_program_is_an_io_error_not_a_panic() {
        assert!(matches!(
            run("melt-no-such-program", &[], &[], b"", &quick()),
            Err(SpawnError::Io(_))
        ));
    }
}
