// ns/nest/spawner.rs — the order loop inside a scope.
//
// The spawner is the one process of a scope that can create a child scope. It is forked by the
// scope's PID 1 before the payload, beside it, so the payload's seccomp filter and Landlock ruleset are
// never installed on it and are never inherited by the children it makes. It holds no capability and
// has no_new_privs set (`ns::run_spawner` does both before it calls `serve`). It reads orders from one
// descriptor the payload never had.
//
// For each spawn order it does two things the host's approval cannot do for it:
//   1. `ParentAuthority::confine` against the policy it pinned at startup, which turns the order's
//      paths into descriptors beneath the pinned grants or refuses by name;
//   2. hands the descriptors, not the paths, to the launch.
// A refusal goes back as a `Reply::Refused` carrying the code, never a weaker child.
//
// It stays single-threaded: a user namespace cannot be created by a multithreaded process, and the
// setup child it forks must be one.

use std::collections::BTreeSet;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;

use super::authority::{Confined, NestRefusal, ParentAuthority};
use super::wire::{self, Order, Reply, SpawnOrder};

/// Children one spawner keeps live. A bound on fan-out through a single scope, not a resource limit.
pub const MAX_LIVE_CHILDREN: usize = 64;

/// Everything a launch uses. The paths of the request are gone: `confined` holds descriptors.
pub struct LaunchPlan {
    pub scope: String,
    pub confined: Confined,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub status: OwnedFd,
    pub barrier: OwnedFd,
    pub cgroup_procs: OwnedFd,
    pub own_order: Option<OwnedFd>,
}

/// Start the child scope's setup process and return its pid in this PID namespace. The real
/// implementation is `ns::NsLaunch`; the fixture tier supplies a stand-in that creates no namespace.
pub trait Launch {
    fn launch(&mut self, plan: LaunchPlan) -> io::Result<i32>;
}

struct Live {
    scope: String,
    pid: i32,
    pidfd: OwnedFd,
}

fn pidfd_open(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the syscall returned a fresh descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn refused(scope: &str, r: &NestRefusal) -> Reply {
    Reply::Refused {
        scope: scope.to_owned(),
        code: r.code().to_owned(),
        detail: r.to_string(),
    }
}

fn exit_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

/// Serve orders on `sock` until the host closes it. Returns the exit code for the spawner process.
pub fn serve(sock: OwnedFd, mut authority: ParentAuthority, launcher: &mut dyn Launch) -> i32 {
    let mut live: Vec<Live> = Vec::new();
    let mut ever: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut polls = vec![libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        polls.extend(live.iter().map(|l| libc::pollfd {
            fd: l.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        // SAFETY: polls is a valid array of pollfd of the given length.
        let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) };
        if rc < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return 1;
        }
        // Exits first, so a reply order is never behind a child that already ended.
        let exited: Vec<usize> = (0..live.len())
            .filter(|i| polls[i + 1].revents != 0)
            .collect();
        for i in exited.into_iter().rev() {
            let l = live.remove(i);
            let mut status = 0;
            // SAFETY: waiting for our own child by pid with a valid status pointer.
            let reaped = unsafe { libc::waitpid(l.pid, &mut status, libc::WNOHANG) };
            let code = if reaped == l.pid {
                exit_code(status)
            } else {
                1
            };
            if wire::send(
                &sock,
                &Reply::Exited {
                    scope: l.scope,
                    code,
                },
                &[],
            )
            .is_err()
            {
                return 1;
            }
        }
        if polls[0].revents == 0 {
            continue;
        }
        let (order, fds) = match wire::recv::<Order>(&sock) {
            Ok(Some(m)) => m,
            // The host closed the channel: it is gone or has finished with this scope.
            Ok(None) => return 0,
            Err(_) => return 1,
        };
        let reply = match order {
            Order::Ping { nonce } => {
                let p = authority.policy();
                Reply::Pong {
                    nonce,
                    incarnation: p.incarnation.clone(),
                    version: p.version,
                    depth: p.depth,
                    pinned: p
                        .grants
                        .iter()
                        .filter_map(|g| {
                            authority
                                .pinned_object(&g.name)
                                .map(|(d, i)| (g.name.clone(), d, i))
                        })
                        .collect(),
                }
            }
            Order::Spawn(spawn) => {
                handle_spawn(&authority, launcher, &mut live, &mut ever, *spawn, fds)
            }
            Order::Narrow { policy } => match authority.narrow(*policy) {
                Ok(()) => Reply::Narrowed {
                    version: authority.policy().version,
                },
                Err(r) => refused("", &r),
            },
        };
        if wire::send(&sock, &reply, &[]).is_err() {
            return 1;
        }
    }
}

fn handle_spawn(
    authority: &ParentAuthority,
    launcher: &mut dyn Launch,
    live: &mut Vec<Live>,
    ever: &mut BTreeSet<String>,
    spawn: SpawnOrder,
    fds: Vec<OwnedFd>,
) -> Reply {
    let scope = spawn.scope.clone();
    let named = |code: &str, detail: &str| Reply::Refused {
        scope: scope.clone(),
        code: code.to_owned(),
        detail: detail.to_owned(),
    };
    if fds.len() != spawn.fd_count() {
        return named(
            "bad-descriptors",
            "a spawn order carries its status, barrier and cgroup descriptors",
        );
    }
    if !ever.insert(spawn.scope.clone()) {
        return named("duplicate-scope", "a scope id is used once");
    }
    if live.len() >= MAX_LIVE_CHILDREN {
        return named(
            "too-many-children",
            "this scope's spawner is at its live child limit",
        );
    }
    let confined = match authority.confine(&spawn.approval) {
        Ok(c) => c,
        Err(r) => return refused(&scope, &r),
    };
    let mut fds = fds.into_iter();
    let (status, barrier, cgroup_procs) = (
        fds.next().unwrap(),
        fds.next().unwrap(),
        fds.next().unwrap(),
    );
    let own_order = fds.next();
    let plan = LaunchPlan {
        scope: scope.clone(),
        confined,
        command: spawn.command,
        cwd: spawn.cwd,
        status,
        barrier,
        cgroup_procs,
        own_order,
    };
    match launcher
        .launch(plan)
        .and_then(|pid| Ok((pid, pidfd_open(pid)?)))
    {
        Ok((pid, pidfd)) => {
            live.push(Live {
                scope: scope.clone(),
                pid,
                pidfd,
            });
            Reply::Spawned { scope, pid }
        }
        Err(e) => Reply::Refused {
            scope,
            code: "launch-failed".to_owned(),
            detail: e.to_string(),
        },
    }
}
