// ns/nest/host.rs — the host's side of a scope: launch a root, order a child, wait for it to be held.
//
// The host owns, for every scope, three things the payload never gets: the write end of the scope's
// barrier pipe (releasing it is activation), the read end of its status pipe, and one end of its order
// channel. It launches the root scope as the top-level launcher always has, with the policy arguments
// added; it creates every deeper scope by sending a spawn order to the parent's spawner, with the
// child's pipes and its `cgroup.procs` as `SCM_RIGHTS`.
//
// No policy is decided here. `Link::spawn` sends an `Approval` that `authority::admit` made, or one a
// test injected, and the spawner re-checks it against the policy it pinned. The host chooses which
// scope's channel an order goes down; it does not name a parent in the order.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::authority::Policy;
use super::wire::{self, Order, Reply, SpawnOrder};
use crate::ns::{self, RunSpec};

/// The host's ends of one scope.
pub struct ChildEnds {
    /// Reads the launcher's status lines: `prepared`, or the step that failed.
    pub status: File,
    /// Writing `BARRIER_RELEASE` here is activation. Dropping it closes the barrier: the held payload
    /// reads EOF and exits without running.
    pub barrier: File,
    /// The scope's own order channel, if it was launched with a spawner.
    pub order: Option<Link>,
}

/// The host's end of a scope's order channel.
pub struct Link {
    sock: OwnedFd,
    exits: Mutex<Vec<(String, i32)>>,
    request: Mutex<()>,
}

fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two descriptors nothing else owns.
    Ok(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn readable(fd: &impl AsFd, timeout: Duration) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd: fd.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one valid pollfd.
        let rc = unsafe { libc::poll(&mut p, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(rc > 0);
    }
}

impl Link {
    pub fn new(sock: OwnedFd) -> Link {
        Link {
            sock,
            exits: Mutex::new(Vec::new()),
            request: Mutex::new(()),
        }
    }

    /// The next reply, or `None` if none came in `timeout`. A closed channel is an error.
    fn next(&self, timeout: Duration) -> io::Result<Option<Reply>> {
        if !readable(&self.sock, timeout)? {
            return Ok(None);
        }
        match wire::recv::<Reply>(&self.sock)? {
            Some((reply, _)) => Ok(Some(reply)),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the scope's spawner closed its channel",
            )),
        }
    }

    /// Send an order and read until its reply. `Exited` events that arrive first are kept for `exits`.
    fn request(
        &self,
        order: &Order,
        fds: &[std::os::fd::BorrowedFd<'_>],
        matches: impl Fn(&Reply) -> bool,
        timeout: Duration,
    ) -> io::Result<Reply> {
        let _one_at_a_time = self.request.lock().unwrap_or_else(|e| e.into_inner());
        wire::send(&self.sock, order, fds)?;
        let until = Instant::now() + timeout;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.next(left)? {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the spawner did not reply",
                    ))
                }
                Some(Reply::Exited { scope, code }) => self
                    .exits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((scope, code)),
                Some(r) if matches(&r) => return Ok(r),
                Some(other) => {
                    return Err(io::Error::other(format!("unexpected reply {other:?}")));
                }
            }
        }
    }

    pub fn ping(&self, nonce: u64, timeout: Duration) -> io::Result<Reply> {
        self.request(
            &Order::Ping { nonce },
            &[],
            |r| matches!(r, Reply::Pong { nonce: n, .. } if *n == nonce),
            timeout,
        )
    }

    /// Order the scope's spawner to pin a narrower policy at a higher version. Returns the version the
    /// spawner now pins, or its refusal. A spawner that predates `nest-narrow` cannot decode the order
    /// and closes its channel: the caller must know the launcher lists `nest-narrow` before sending.
    pub fn narrow(&self, policy: Policy, timeout: Duration) -> io::Result<Result<u64, String>> {
        let reply = self.request(
            &Order::Narrow {
                policy: Box::new(policy),
            },
            &[],
            |r| matches!(r, Reply::Narrowed { .. } | Reply::Refused { .. }),
            timeout,
        )?;
        Ok(match reply {
            Reply::Narrowed { version } => Ok(version),
            Reply::Refused { code, detail, .. } => Err(format!("{code}: {detail}")),
            other => Err(format!("unexpected reply {other:?}")),
        })
    }

    /// Order a child scope. `procs` is the child's `cgroup.procs`, opened for writing. Returns the
    /// spawner's reply and, if it launched the child, the host's ends of it.
    pub fn spawn(
        &self,
        order: SpawnOrder,
        procs: &File,
        timeout: Duration,
    ) -> io::Result<(Reply, Option<ChildEnds>)> {
        let (status, status_w) = pipe()?;
        // The scope reads the barrier; the host keeps the only write end.
        let (barrier_r, barrier_w) = pipe()?;
        let barrier_host = File::from(barrier_w);
        let own = if order.own_spawner {
            Some(wire::pair()?)
        } else {
            None
        };
        let mut fds = vec![status_w.as_fd(), barrier_r.as_fd(), procs.as_fd()];
        if let Some((_, scope_end)) = &own {
            fds.push(scope_end.as_fd());
        }
        let scope = order.scope.clone();
        let reply = self.request(
            &Order::Spawn(Box::new(order)),
            &fds,
            |r| matches!(r, Reply::Spawned { scope: s, .. } | Reply::Refused { scope: s, .. } if *s == scope),
            timeout,
        )?;
        match reply {
            Reply::Spawned { .. } => Ok((
                reply,
                Some(ChildEnds {
                    status,
                    barrier: barrier_host,
                    order: own.map(|(host_end, _)| Link::new(host_end)),
                }),
            )),
            other => Ok((other, None)),
        }
    }

    /// The exits seen so far, drained.
    pub fn exits(&self) -> Vec<(String, i32)> {
        std::mem::take(&mut *self.exits.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Wait for `scope` to be reported exited, up to `timeout`. Returns its exit code.
    pub fn wait_exit(&self, scope: &str, timeout: Duration) -> io::Result<Option<i32>> {
        let until = Instant::now() + timeout;
        loop {
            {
                let mut exits = self.exits.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(i) = exits.iter().position(|(s, _)| s == scope) {
                    return Ok(Some(exits.remove(i).1));
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let _one_at_a_time = self.request.lock().unwrap_or_else(|e| e.into_inner());
            match self.next(left.min(Duration::from_millis(50)))? {
                Some(Reply::Exited { scope, code }) => self
                    .exits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((scope, code)),
                Some(other) => return Err(io::Error::other(format!("unexpected reply {other:?}"))),
                None => {}
            }
        }
    }
}

/// Read until the scope says it is held, or says why it is not.
pub fn wait_prepared(ends: &mut ChildEnds, timeout: Duration) -> Result<(), String> {
    match crate::launcher::barrier::read_line(&mut ends.status, timeout) {
        Ok(Some(l)) if l == ns::PREPARED_LINE => Ok(()),
        Ok(Some(l)) => Err(match ns::parse_status_line(&l) {
            Some((step, errno)) => {
                format!("setup failed at {}: {}", step.name(), ns::errno_name(errno))
            }
            None => format!("unexpected status line {l:?}"),
        }),
        Ok(None) => Err("the scope closed its status pipe without saying prepared".to_owned()),
        Err(e) => Err(format!("status pipe: {e}")),
    }
}

impl ChildEnds {
    /// The activation write. The tree calls this inside its critical section.
    pub fn release(&mut self) -> io::Result<()> {
        use std::io::Write;
        self.barrier.write_all(&[ns::BARRIER_RELEASE])
    }
}

/// Launch a root scope: `launcher run ...` with the policy arguments and the three descriptors the
/// protocol fixes. Returns the launcher process and the host's ends once the scope is held at its barrier.
pub fn launch_root(
    launcher: &Path,
    spec: &RunSpec,
    policy: &Policy,
    timeout: Duration,
) -> io::Result<(Child, ChildEnds)> {
    let mut spec = spec.clone();
    spec.barrier = true;
    let mut args = spec.to_args();
    let split = args
        .iter()
        .position(|a| a == "--")
        .expect("to_args ends with --");
    let nest: Vec<_> = policy.to_args();
    args.splice(split..split, nest);

    let (status, status_w) = pipe()?;
    let (barrier_r, barrier_w) = pipe()?;
    let barrier_w = File::from(barrier_w);
    let (host_end, scope_end) = wire::pair()?;
    let (sw, br, oe) = (
        status_w.as_raw_fd(),
        barrier_r.as_raw_fd(),
        scope_end.as_raw_fd(),
    );
    let mut cmd = Command::new(launcher);
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp")
        .stdin(Stdio::null());
    // SAFETY: fcntl, dup2, close_range and prctl only, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let hs = libc::fcntl(sw, libc::F_DUPFD, 10);
            let hb = libc::fcntl(br, libc::F_DUPFD, 10);
            let ho = libc::fcntl(oe, libc::F_DUPFD, 10);
            if hs < 0
                || hb < 0
                || ho < 0
                || libc::dup2(hs, ns::STATUS_FD) < 0
                || libc::dup2(hb, ns::BARRIER_FD) < 0
                || libc::dup2(ho, ns::ORDER_FD) < 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::close_range(ns::ORDER_FD as u32 + 1, u32::MAX, 0);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            Ok(())
        });
    }
    let child = cmd.spawn();
    drop((status_w, barrier_r, scope_end));
    let child = child?;
    let mut ends = ChildEnds {
        status,
        barrier: barrier_w,
        order: Some(Link::new(host_end)),
    };
    match wait_prepared(&mut ends, timeout) {
        Ok(()) => Ok((child, ends)),
        Err(why) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            Err(io::Error::other(why))
        }
    }
}
