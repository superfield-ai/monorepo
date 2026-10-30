// ns/nest/wire.rs — the host's channel to a scope's spawner.
//
// One `SOCK_SEQPACKET` socket pair per scope: the host keeps one end, the scope's spawner the other.
// A message is one JSON object, at most `MAX_MESSAGE` bytes, with up to `MAX_FDS` descriptors as
// `SCM_RIGHTS`. The channel *is* the authentication: an order is the host's because it arrived on the
// descriptor only the host holds, and the scope an order is for is the scope whose spawner holds the
// other end. A request names no parent and carries no path to a socket (nesting paper, layer 1).
//
// The descriptors are the child's pipes and the cgroup file, never a path. `SCM_RIGHTS` is
// `rustix::net::sendmsg` / `recvmsg`, not hand-written control-message code.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;

use rustix::io::{IoSlice, IoSliceMut};
use rustix::net::{
    recvmsg, sendmsg, socketpair, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage,
    RecvFlags, ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags,
    SocketType,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::authority::Approval;

pub const MAX_MESSAGE: usize = 64 * 1024;
pub const MAX_FDS: usize = 4;

/// What the host asks a scope's spawner to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Order {
    /// Say what you pinned. The positive control that the channel and the spawner are live.
    Ping { nonce: u64 },
    /// Create a child scope. Descriptors, in order: the child's status pipe (write end), its barrier
    /// pipe (read end), its cgroup's `cgroup.procs` opened for writing, and, if `own_spawner`, the
    /// scope end of the child's own order channel.
    Spawn(Box<SpawnOrder>),
    /// Replace the pinned policy with a narrower one at a higher version (launcher feature
    /// `nest-narrow`). A policy that is not strictly narrower is refused and nothing changes.
    Narrow {
        policy: Box<super::authority::Policy>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpawnOrder {
    pub scope: String,
    pub approval: Approval,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    /// The child may create children of its own, so it gets a spawner and an order channel.
    pub own_spawner: bool,
}

impl SpawnOrder {
    /// How many descriptors the order must carry.
    pub fn fd_count(&self) -> usize {
        3 + usize::from(self.own_spawner)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Pong {
        nonce: u64,
        incarnation: String,
        version: u64,
        depth: u32,
        /// Each pinned grant: name, device, inode.
        pinned: Vec<(String, u64, u64)>,
    },
    Spawned {
        scope: String,
        /// The setup child's pid in the spawner's PID namespace. Not an identity; the host records the
        /// identity it observes.
        pid: i32,
    },
    Refused {
        scope: String,
        code: String,
        detail: String,
    },
    Exited {
        scope: String,
        code: i32,
    },
    /// The spawner now pins this version. It refuses approvals made against any other.
    Narrowed {
        version: u64,
    },
}

/// A connected pair; both ends close on exec here, so a launch hands one on by `dup2` explicitly.
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(io::Error::from)
}

pub fn send<T: Serialize>(sock: &impl AsFd, msg: &T, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    if body.len() > MAX_MESSAGE || fds.len() > MAX_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message too large",
        ));
    }
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        control.push(SendAncillaryMessage::ScmRights(fds));
    }
    let sent = sendmsg(
        sock,
        &[IoSlice::new(&body)],
        &mut control,
        SendFlags::NOSIGNAL,
    )
    .map_err(io::Error::from)?;
    if sent != body.len() {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "short message"));
    }
    Ok(())
}

/// Receive one message. `Ok(None)` is the peer closing. Received descriptors are close-on-exec.
pub fn recv<T: DeserializeOwned>(sock: &impl AsFd) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut buf = vec![0u8; MAX_MESSAGE];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let got = loop {
        match recvmsg(
            sock,
            &mut [IoSliceMut::new(&mut buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            other => break other.map_err(io::Error::from)?,
        }
    };
    let mut fds = Vec::new();
    for m in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = m {
            fds.extend(received);
        }
    }
    if got.flags.contains(ReturnFlags::TRUNC) || got.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message or descriptors truncated",
        ));
    }
    if got.bytes == 0 && fds.is_empty() {
        return Ok(None);
    }
    let msg = serde_json::from_slice(&buf[..got.bytes])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((msg, fds)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn a_message_and_a_descriptor_cross_the_pair() {
        let (a, b) = pair().unwrap();
        let mut p = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (r, mut w) = unsafe { (OwnedFd::from_raw_fd(p[0]), std::fs::File::from_raw_fd(p[1])) };
        send(&a, &Order::Ping { nonce: 7 }, &[r.as_fd()]).unwrap();
        let (order, mut fds): (Order, _) = recv(&b).unwrap().unwrap();
        assert_eq!(order, Order::Ping { nonce: 7 });
        assert_eq!(fds.len(), 1);
        w.write_all(b"x").unwrap();
        let mut got = std::fs::File::from(fds.remove(0));
        let mut byte = [0u8; 1];
        got.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
        // A received descriptor is close-on-exec.
        let flags = unsafe { libc::fcntl(got.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    #[test]
    fn a_closed_peer_is_none_and_an_oversized_message_is_refused() {
        let (a, b) = pair().unwrap();
        let big = Order::Spawn(Box::new(SpawnOrder {
            scope: "s".into(),
            approval: Approval {
                parent_incarnation: "p".into(),
                policy_version: 1,
                child_incarnation: "c".into(),
                request: super::super::authority::ChildRequest {
                    root: "/r".into(),
                    binds: vec![],
                    bounds: super::super::authority::Bounds {
                        memory_bytes: 1,
                        pids: 1,
                    },
                    network: super::super::authority::Network::PrivateLoopback,
                    identity: super::super::authority::Identity { map_user: None },
                    capabilities: vec![],
                    credentials: vec![],
                    nest_depth: 0,
                    required: vec![],
                },
            },
            command: vec!["x".repeat(MAX_MESSAGE)],
            cwd: "/".into(),
            own_spawner: false,
        }));
        assert!(send(&a, &big, &[]).is_err());
        drop(a);
        assert!(recv::<Order>(&b).unwrap().is_none());
    }

    #[test]
    fn garbage_is_an_error_not_an_order() {
        let (a, b) = pair().unwrap();
        let n = unsafe { libc::write(a.as_raw_fd(), b"{\"op\":\"spawn\"}".as_ptr().cast(), 14) };
        assert_eq!(n, 14);
        assert!(recv::<Order>(&b).is_err());
    }
}
