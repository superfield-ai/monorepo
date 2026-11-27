//! `forgectl-sync-all-survives-caller-timeout`: the detached CI recorder.
//!
//! `run-ci`, `sync-all` and `sync-all-features` run in a process the caller
//! cannot cut off. [`detach`] splits the process three ways before the plan is
//! loaded:
//!
//! - the **client** is the process the caller started. It relays the output
//!   and exits with the command's status. Killing it changes nothing else.
//! - the **recorder** is in its own session and is nobody's child the caller
//!   knows, so a signal to the client's process group or a walk of its process
//!   tree does not reach it. It holds none of the caller's descriptors. It
//!   waits for the worker and hands its status to the client.
//! - the **worker**, the recorder's child, runs the command: it waits for the
//!   run, records the verdict and saves the plan, whether or not the client is
//!   still there.
//!
//! The worker's output goes to two files under `<state_dir>/ci-recorder/`, never
//! to a pipe the caller could close. The client removes them once it has
//! relayed them all, so only a run whose client was cut off leaves them.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

/// Return in the worker, which goes on to run the command. The client and the
/// recorder never return: each exits here. Call it while the process has one
/// thread. An `Err` means nothing was started.
pub(crate) fn detach(command: &'static str, state_dir: &Path) -> Result<(), String> {
    let output = Output::create(state_dir)?;
    let (status_read, status_write) = pipe()?;
    let _ = std::io::stdout().flush();
    // SAFETY: the process has one thread, so the child may run any code.
    match unsafe { libc::fork() } {
        -1 => Err(format!("fork: {}", std::io::Error::last_os_error())),
        0 => {
            drop(status_read);
            record(output, status_write);
            Ok(())
        }
        intermediate => {
            drop(status_write);
            relay(command, output, status_read, intermediate)
        }
    }
}

/// The two files the worker writes and the client relays.
struct Output {
    out_path: PathBuf,
    err_path: PathBuf,
    out: File,
    err: File,
}

impl Output {
    fn create(state_dir: &Path) -> Result<Self, String> {
        let dir = state_dir.join("ci-recorder");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        // The state directory may be relative; the paths are printed.
        let dir = dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let stem = format!("{}-{nanos}", std::process::id());
        let create = |path: &Path| {
            std::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))
        };
        let out_path = dir.join(format!("{stem}.out"));
        let err_path = dir.join(format!("{stem}.err"));
        let out = create(&out_path)?;
        let err = create(&err_path)?;
        Ok(Output {
            out_path,
            err_path,
            out,
            err,
        })
    }
}

fn pipe() -> Result<(File, File), String> {
    let mut fds: [RawFd; 2] = [0; 2];
    // SAFETY: `fds` holds the two descriptors `pipe2` writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: both descriptors are new and owned by nothing else.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// In the first child: leave the caller's session, fork the recorder, and in
/// the recorder fork the worker. Returns only in the worker.
fn record(output: Output, status: File) {
    // SAFETY: still one thread. `_exit` runs no destructor or flush that
    // belongs to the client.
    unsafe {
        libc::setsid();
        match libc::fork() {
            -1 => libc::_exit(1),
            0 => {}
            _ => libc::_exit(0),
        }
    }
    let null = File::options().read(true).write(true).open("/dev/null");
    // SAFETY: `dup2` onto the three standard descriptors of this process.
    unsafe {
        match &null {
            Ok(null) => libc::dup2(null.as_raw_fd(), 0),
            Err(_) => libc::close(0),
        };
        if libc::dup2(output.out.as_raw_fd(), 1) < 0 || libc::dup2(output.err.as_raw_fd(), 2) < 0 {
            libc::_exit(1);
        }
    }
    drop((null, output));
    // Nothing the caller passed down stays open here: not a pipe it waits on,
    // and not a lock it holds. Only the status pipe is kept.
    forge_core::inherited_fds::close_inherited_fds_except(status.as_raw_fd());
    // SAFETY: still one thread.
    let worker = unsafe { libc::fork() };
    if worker == 0 {
        drop(status);
        return;
    }
    let mut status = status;
    let code = if worker < 0 {
        eprintln!("Error: fork: {}", std::io::Error::last_os_error());
        1
    } else {
        // A client that is gone makes these writes fail, which changes nothing.
        let _ = status.write_all(&worker.to_le_bytes());
        wait_for(worker)
    };
    let _ = status.write_all(&code.to_le_bytes());
    // SAFETY: ends the recorder without running anything of the client's.
    unsafe { libc::_exit(0) }
}

/// The exit code of child `pid`, `128 + signal` when a signal ended it.
fn wait_for(pid: libc::pid_t) -> i32 {
    let mut raw = 0;
    loop {
        // SAFETY: `raw` is a valid out pointer.
        let got = unsafe { libc::waitpid(pid, &mut raw, 0) };
        if got == pid {
            break;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return 1;
        }
    }
    if libc::WIFSIGNALED(raw) {
        128 + libc::WTERMSIG(raw)
    } else {
        libc::WEXITSTATUS(raw)
    }
}

/// The client: copy the worker's output to the caller's descriptors until the
/// recorder names the status, then exit with it.
fn relay(command: &str, output: Output, mut status: File, intermediate: libc::pid_t) -> ! {
    // Registered before anything is relayed: a caller that has read a line
    // and then stops this process is told what keeps going.
    let stop = StopSignals::register();
    wait_for(intermediate);
    let mut word = [0u8; 4];
    let worker = status
        .read_exact(&mut word)
        .ok()
        .map(|()| i32::from_le_bytes(word));
    if let Some(worker) = worker {
        stop.say_when_stopped(format!(
            "{command}: client stopped without cancelling; CI run {worker} keeps going in a \
             detached recorder, which records its verdict, and holds its slot until it ends. \
             Its output is in {} and {}. Cancel it with: forgectl ci cancel {worker}",
            output.out_path.display(),
            output.err_path.display()
        ));
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut word = [0u8; 4];
        let code = status
            .read_exact(&mut word)
            .ok()
            .map(|()| i32::from_le_bytes(word));
        let _ = sender.send(code);
    });
    let mut out = Tail::open(&output.out_path);
    let mut err = Tail::open(&output.err_path);
    let code = loop {
        let answer = receiver.recv_timeout(Duration::from_millis(20));
        out.copy_to(&mut std::io::stdout());
        err.copy_to(&mut std::io::stderr());
        match answer {
            Ok(code) => break code,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break None,
        }
    };
    let Some(code) = code else {
        eprintln!(
            "Error: {command}: the detached CI recorder ended without a status. Its output is in \
             {} and {}",
            output.out_path.display(),
            output.err_path.display()
        );
        std::process::exit(1);
    };
    let _ = std::fs::remove_file(&output.out_path);
    let _ = std::fs::remove_file(&output.err_path);
    std::process::exit(code);
}

/// One of the worker's output files, read from where the last read ended.
struct Tail(Option<File>);

impl Tail {
    fn open(path: &Path) -> Self {
        Tail(File::open(path).ok())
    }

    /// A caller that closed its end loses the output, never the run.
    fn copy_to(&mut self, to: &mut impl Write) {
        if let Some(file) = &mut self.0 {
            let _ = std::io::copy(file, to);
            let _ = to.flush();
        }
    }
}

/// The signals that stop a client. No signal handler here is ours: tokio's
/// signal driver (its registry's handler only writes to a self-pipe) wakes a
/// watcher thread, which prints on an ordinary thread and exits
/// `128 + signal` (`forgectl-ci-cancel-command`).
struct StopSignals(
    Option<(
        tokio::runtime::Runtime,
        Vec<(tokio::signal::unix::Signal, i32)>,
    )>,
);

impl StopSignals {
    fn register() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
        else {
            return StopSignals(None);
        };
        let kinds = [
            (SignalKind::interrupt(), 2),
            (SignalKind::terminate(), 15),
            (SignalKind::hangup(), 1),
        ];
        let streams = {
            let _guard = runtime.enter();
            kinds
                .iter()
                .filter_map(|(kind, number)| signal(*kind).ok().map(|s| (s, *number)))
                .collect()
        };
        StopSignals(Some((runtime, streams)))
    }

    fn say_when_stopped(self, message: String) {
        let Some((runtime, mut streams)) = self.0 else {
            return;
        };
        std::thread::spawn(move || {
            let number = runtime.block_on(std::future::poll_fn(|cx| {
                for (stream, number) in streams.iter_mut() {
                    if stream.poll_recv(cx).is_ready() {
                        return std::task::Poll::Ready(*number);
                    }
                }
                std::task::Poll::Pending
            }));
            eprintln!("{message}");
            std::process::exit(128 + number);
        });
    }
}
