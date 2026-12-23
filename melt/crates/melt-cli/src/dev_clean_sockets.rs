//! Where the file of a bound unix socket is now.
//!
//! `/proc/net/unix` keeps the path a socket was bound at, also after its file is renamed. CCSD binds in a private
//! directory and renames (`bind_private_group` in `ccsd/crates/peercred/src/lib.rs`). The kernel's socket diagnostics
//! give the device and the inode of each socket's file, which a rename on one filesystem keeps, so a file with both is
//! that socket's. The query needs no privilege and connects to no socket.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

/// A file's device and inode as the kernel's socket diagnostics give them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileId {
    device: u32,
    inode: u32,
}

impl FileId {
    fn of(file: &Metadata) -> FileId {
        FileId {
            // The kernel's own form of a device number, which is not the one `stat` returns.
            device: (libc::major(file.dev()) << 20) | libc::minor(file.dev()),
            // The diagnostics hold the low 32 bits.
            inode: file.ino() as u32,
        }
    }
}

/// `SOCK_DIAG_BY_FAMILY`, `UDIAG_SHOW_VFS` and `UNIX_DIAG_VFS` of `linux/sock_diag.h` and `linux/unix_diag.h`.
const BY_FAMILY: u16 = 20;
const SHOW_VFS: u32 = 2;
const ATTRIBUTE_VFS: u16 = 1;
/// The lengths of `nlmsghdr`, `unix_diag_req` and `unix_diag_msg`.
const HEADER: usize = 16;
const REQUEST: usize = 24;
const MESSAGE: usize = 16;

/// The file of each bound unix socket of this network namespace, by the socket's inode number, which is the one
/// `/proc/net/unix` lists.
pub fn files() -> io::Result<BTreeMap<u64, FileId>> {
    // SAFETY: plain integers go in. The descriptor that comes out is owned here alone.
    let socket = unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    let mut request = Vec::with_capacity(HEADER + REQUEST);
    request.extend(((HEADER + REQUEST) as u32).to_ne_bytes());
    request.extend(BY_FAMILY.to_ne_bytes());
    request.extend(((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    request.extend([0; 8]); // sequence and port
    request.extend([libc::AF_UNIX as u8, 0, 0, 0]);
    request.extend(u32::MAX.to_ne_bytes()); // every state
    request.extend(0u32.to_ne_bytes()); // every inode
    request.extend(SHOW_VFS.to_ne_bytes());
    request.extend([0; 8]); // cookie

    // SAFETY: the pointer and the length are those of `request`.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = BTreeMap::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        // SAFETY: the pointer and the length are those of `buffer`.
        let read = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            )
        };
        match usize::try_from(read) {
            Err(_) => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(length) => {
                if read_reply(&buffer[..length], &mut found)? {
                    return Ok(found);
                }
            }
        }
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Add the sockets of one reply to `found`. True when it was the last.
fn read_reply(mut reply: &[u8], found: &mut BTreeMap<u64, FileId>) -> io::Result<bool> {
    while let (Some(length), Some(kind)) = (u32_at(reply, 0), u16_at(reply, 4)) {
        let length = length as usize;
        let message = reply
            .get(HEADER..length)
            .ok_or(io::ErrorKind::InvalidData)?;
        match i32::from(kind) {
            libc::NLMSG_DONE => return Ok(true),
            libc::NLMSG_ERROR => {
                let code = u32_at(message, 0).map_or(0, |code| (code as i32).wrapping_neg());
                return Err(io::Error::from_raw_os_error(code));
            }
            _ => {
                if let (Some(inode), Some(file)) = (u32_at(message, 4), file_of(message)) {
                    found.insert(u64::from(inode), file);
                }
            }
        }
        reply = reply.get(length.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok(false)
}

/// The file a socket's message names. A socket with no file has none.
fn file_of(message: &[u8]) -> Option<FileId> {
    let mut rest = message.get(MESSAGE..)?;
    loop {
        let length = usize::from(u16_at(rest, 0)?);
        if u16_at(rest, 2)? == ATTRIBUTE_VFS {
            return Some(FileId {
                inode: u32_at(rest, 4)?,
                device: u32_at(rest, 8)?,
            });
        }
        // An attribute is no shorter than its own head.
        rest = rest.get(length.max(4).next_multiple_of(4)..)?;
    }
}

/// True when the socket whose file is `file` is at `path`. With no `file` known, any socket there is taken for it.
pub fn is_at(path: &Path, file: Option<FileId>) -> bool {
    fs::symlink_metadata(path).is_ok_and(|there| {
        there.file_type().is_socket() && file.is_none_or(|file| FileId::of(&there) == file)
    })
}

/// Where each file of `wanted` is under `roots`, nearest to a root first. It follows no symlink, ends once each is
/// found, and passes over a directory it cannot read, so a file that is there may be missing from the answer.
pub fn find(roots: BTreeSet<PathBuf>, wanted: &BTreeSet<FileId>) -> BTreeMap<FileId, PathBuf> {
    let mut found = BTreeMap::new();
    let mut dirs = VecDeque::from_iter(roots);
    while found.len() < wanted.len() {
        let Some(dir) = dirs.pop_front() else { break };
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                dirs.push_back(entry.path());
            } else if kind.is_socket() {
                let file = entry.metadata().map(|file| FileId::of(&file));
                if let Some(file) = file.ok().filter(|file| wanted.contains(file)) {
                    found.entry(file).or_insert_with(|| entry.path());
                }
            }
        }
    }
    found
}
